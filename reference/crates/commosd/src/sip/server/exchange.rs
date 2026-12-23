//! The front desk: every message arrives here and goes to the phone system it is for.
//!
//! Several organisations can share one box. Each has a [`SipServer`] of its own, with its own
//! extensions, trunks and calls, so one can never reach into another. They share the SIP port. A new
//! request is for the organisation whose domain it is addressed to or from; a carrier's call is for
//! whoever has the number. Anything else, and all of it when there is only one, is for the first,
//! which is the box's owner.

use super::*;
use crate::sip::door::Door;
use commos_core::entities::document::Organisation;
use std::sync::RwLock;

struct Member {
    server: Arc<SipServer>,
    /// The name phones know it by.
    domain: Option<String>,
    slug: String,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for Member {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
        self.server.forget_trunks();
    }
}

pub struct Exchange {
    pub door: Arc<Door>,
    /// The owner's first.
    members: RwLock<Vec<Arc<Member>>>,
    udp: OnceLock<Arc<UdpSocket>>,
}

/// The domain an organisation's phones use, if it was given one.
pub fn domain_of(o: &Organisation) -> Option<String> {
    let d = o.settings.as_ref()?.get("sip_domain")?.as_str()?.trim().to_ascii_lowercase();
    (!d.is_empty()).then_some(d)
}

impl Member {
    fn new(server: Arc<SipServer>, domain: Option<String>, slug: String) -> Arc<Member> {
        let tasks = vec![
            tokio::spawn(server.clone().watch_trunks()).abort_handle(),
            tokio::spawn(server.clone().follow_mailboxes()).abort_handle(),
        ];
        Arc::new(Member { server, domain, slug, tasks })
    }

    fn answers_to(&self, host: &str) -> bool {
        // `slug.example.com`, but not a slug that is the beginning of an address.
        let first_label = || host.split('.').next().filter(|_| host.parse::<IpAddr>().is_err());
        self.domain.as_deref() == Some(host) || (!self.slug.is_empty() && first_label() == Some(&self.slug))
    }
}

impl Exchange {
    /// With `owner`'s phone system, and nobody else's yet.
    pub fn new(door: Arc<Door>, owner: Arc<SipServer>) -> Arc<Exchange> {
        let x = Arc::new(Exchange {
            door,
            members: RwLock::new(vec![Member::new(owner, None, String::new())]),
            udp: OnceLock::new(),
        });
        let weak = Arc::downgrade(&x);
        x.door.never_block(move |ip| {
            weak.upgrade().is_some_and(|x| x.members().iter().any(|m| m.server.has_carrier_at(ip)))
        });
        x
    }

    fn members(&self) -> Vec<Arc<Member>> {
        self.members.read().expect("members").clone()
    }

    fn owner(&self) -> Arc<SipServer> {
        self.members.read().expect("members")[0].server.clone()
    }

    /// Take in who has joined, left, or changed its name. `open` sets up a phone system.
    pub fn set_members(&self, all: &[Organisation], open: impl Fn(Uuid) -> Arc<SipServer>) {
        let now = self.members();
        let owner = now[0].server.cfg.tenant;
        let mut next = vec![now[0].clone()];
        let mut changed = false;
        for o in all.iter().filter(|o| o.base.id != owner && o.base.id == o.base.tenant_id) {
            let (domain, slug) = (domain_of(o), o.slug.to_ascii_lowercase());
            let known = now.iter().find(|m| m.server.cfg.tenant == o.base.id);
            next.push(match known {
                Some(m) if m.domain == domain && m.slug == slug => m.clone(),
                Some(m) => {
                    changed = true;
                    Member::new(m.server.clone(), domain, slug)
                }
                None => {
                    changed = true;
                    tracing::info!(name = %o.name, ?domain, "answering calls for another organisation");
                    let server = open(o.base.id);
                    if let Some(s) = self.udp.get() {
                        let _ = server.udp.set(s.clone());
                    }
                    Member::new(server, domain, slug)
                }
            });
        }
        if changed || next.len() != now.len() {
            *self.members.write().expect("members") = next;
        }
    }

    /// Carry out the control plane's commands on the actual phones, forever.
    pub async fn control_loop(self: Arc<Self>, mut commands: mpsc::UnboundedReceiver<crate::media::MediaCommand>) {
        while let Some(cmd) = commands.recv().await {
            use crate::media::MediaCommand::*;
            let members = self.members();
            let server = match &cmd {
                Originate { tenant_id, .. } => members.iter().find(|m| m.server.cfg.tenant == *tenant_id),
                Hold { call_id } | Resume { call_id } | Hangup { call_id } | Transfer { call_id, .. } | Add { call_id, .. } => members
                    .iter()
                    .find(|m| m.server.calls.lock().expect("calls").contains_key(call_id)),
            };
            // One that is for nobody the owner's says so.
            server.unwrap_or(&members[0]).server.clone().carry_out(cmd).await;
        }
    }

    /// Bind `bind` and serve SIP over UDP forever. Returns only if the socket cannot be bound. Phones
    /// noted in `known` were connected when we last stopped.
    pub async fn run(self: Arc<Self>, bind: SocketAddr, known: &std::path::Path) -> std::io::Result<()> {
        let socket = Arc::new(UdpSocket::bind(bind).await?);
        self.owner().svc.registrations.bring_back(known, &socket);
        self.serve(socket).await
    }

    /// Whether anybody is on the phone, or about to be.
    pub fn is_busy(&self) -> bool {
        self.members().iter().any(|m| !m.server.calls.lock().expect("calls").is_empty())
    }

    /// What an organisation's phones are doing.
    pub fn lit(&self, tenant: Uuid) -> super::Lit {
        self.members().iter().find(|m| m.server.cfg.tenant == tenant).map(|m| m.server.lit()).unwrap_or_default()
    }

    /// Send a request that belongs to no call along a phone's connection, and wait for the answer. `request`
    /// makes it from its `Via` and our address.
    pub async fn ask(&self, tenant: Uuid, flow: &Responder, request: impl Fn(String, SocketAddr) -> String) -> Option<SipMessage> {
        let server = self.members().iter().find(|m| m.server.cfg.tenant == tenant)?.server.clone();
        let branch = message::branch();
        let request = request(server.via(flow, &branch), server.sip_addr(flow));
        server.transact(flow, &branch, &request).await
    }

    pub(super) async fn serve(self: Arc<Self>, socket: Arc<UdpSocket>) -> std::io::Result<()> {
        if let Ok(local) = socket.local_addr() {
            tracing::info!(addr = %local, "SIP signalling listening (UDP)");
        }
        let _ = self.udp.set(socket.clone());
        for m in self.members() {
            let _ = m.server.udp.set(socket.clone());
        }

        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            let (len, src) = match socket.recv_from(&mut buf).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!(error = %e, "SIP recv_from error; continuing");
                    continue;
                }
            };
            if !self.door.may_speak(src.ip()) {
                continue;
            }
            // On a task of its own, so one slow request (a digest lookup, a full disk) cannot hold
            // up everybody else's.
            let resp = Responder::Udp { socket: socket.clone(), dst: src };
            let datagram = buf[..len].to_vec();
            let exchange = self.clone();
            tokio::spawn(async move {
                if let Err(e) = exchange.handle(&resp, &datagram).await {
                    tracing::debug!(error = %e, %src, "dropping SIP datagram");
                }
            });
        }
    }

    /// Parse one received SIP message and pass it on, replying via `resp`. The same path serves a UDP
    /// datagram and a message framed off a connection ([`crate::sip::stream`]).
    pub async fn handle(&self, resp: &Responder, bytes: &[u8]) -> std::io::Result<()> {
        let src = resp.peer();
        let msg = match message::parse(bytes) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, %src, "unparseable SIP message");
                return Ok(());
            }
        };
        if msg.method().is_some() && self.door.is_scanner(src.ip(), msg.user_agent()) {
            return Ok(());
        }
        self.server_for(&msg, src).await.dispatch(resp, msg).await
    }

    async fn server_for(&self, msg: &SipMessage, src: SocketAddr) -> Arc<SipServer> {
        let members = {
            let m = self.members.read().expect("members");
            if m.len() == 1 {
                return m[0].server.clone();
            }
            m.clone()
        };
        let pick = |m: &Arc<Member>| m.server.clone();
        // Part of something already under way.
        if msg.method().is_none() {
            let branch = msg.via_branch();
            let waits = |m: &&Arc<Member>| {
                branch.as_ref().is_some_and(|b| m.server.waiting.lock().expect("transactions").contains_key(b))
            };
            if let Some(m) = members.iter().find(waits) {
                return pick(m);
            }
        }
        if let Some(m) = members.iter().find(|m| m.server.dialog_of(msg).is_some()) {
            return pick(m);
        }
        // Something new: whose domain is it?
        let uris = [msg.request_uri().map(str::to_string), msg.header("To").and_then(extract_uri), msg.header("From").and_then(extract_uri)];
        for host in uris.iter().flatten().filter_map(|u| host_part(u)) {
            if let Some(m) = members.iter().find(|m| m.answers_to(&host)) {
                return pick(m);
            }
        }
        if msg.method() == Some("INVITE") {
            for m in &members {
                if m.server.is_carrier(msg, src).await && m.server.number_called(msg).await.is_some() {
                    return pick(m);
                }
            }
        }
        self.owner()
    }

    pub async fn warn_about_shadowed_extensions(&self) {
        self.owner().warn_about_shadowed_extensions().await;
    }
}

/// The host of a SIP URI, without its port: `sip:200@Example.com:5060;x` → `example.com`.
fn host_part(uri: &str) -> Option<String> {
    let s = uri.trim().trim_start_matches("sips:").trim_start_matches("sip:");
    let s = s.rsplit_once('@').map_or(s, |(_, h)| h);
    let host = s.split([':', ';', '?', '>']).next()?.trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_of_uris() {
        for (uri, host) in [
            ("sip:200@Example.com:5060;transport=tls", Some("example.com")),
            ("sips:acme.example", Some("acme.example")),
            ("sip:200@10.0.0.1", Some("10.0.0.1")),
            ("sip:", None),
        ] {
            assert_eq!(host_part(uri).as_deref(), host, "{uri}");
        }
    }
}
