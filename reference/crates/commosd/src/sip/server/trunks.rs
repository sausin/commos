//! Keeping in touch with carriers: logging in, noticing when one is down, and recognising their
//! calls.
//!
//! Each gateway has a task that sends it something every [`EVERY`]: a REGISTER when its login is
//! due, otherwise an OPTIONS. Any answer means it is up. That also keeps a router's opening to it
//! alive, so its calls can come in.

use super::*;
use crate::control::trunking::{LineStatus, Login};
use commos_core::entities::gateway::{GatewayHealth, GatewayKind};

/// How often each gateway is checked. Shorter than the 30 s after which many routers forget a
/// UDP conversation.
const EVERY: Duration = Duration::from_secs(25);
/// The same while it is not answering.
const RETRY: Duration = Duration::from_secs(10);
/// How long a login is asked to last.
const EXPIRES: u64 = 600;

/// A gateway we are in touch with.
pub(super) struct Watched {
    /// Where its calls come from.
    addrs: Vec<SocketAddr>,
    /// Put in the Contact we register, so a call sent there is known to be from this carrier
    /// whatever address it comes from.
    token: String,
    /// What the task was started with; a change restarts it.
    settings: (String, Option<(String, String)>),
    task: tokio::task::AbortHandle,
}

/// The Contact parameter that holds [`Watched::token`].
const TOKEN: &str = "line";

impl SipServer {
    /// Look after every gateway, forever, as they are added, changed and removed.
    pub async fn watch_trunks(self: Arc<Self>) {
        // Started just before the socket they are reached through is there.
        for _ in 0..100 {
            if self.udp.get().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        loop {
            let table = self.svc.table.get().await;
            let mut wanted = HashMap::new();
            for gw in table.gateways.iter().filter(|g| g.kind == GatewayKind::Sip && g.is_enabled()) {
                if let Some(address) = gw.address.clone().filter(|a| !a.is_empty()) {
                    wanted.insert(gw.base.id, (address, table.trunk_of(gw).filter(|t| t.registers()).and_then(|t| t.credentials())));
                }
            }
            self.links.lock().expect("links").retain(|a, _| wanted.values().any(|(w, _)| w == a));
            {
                let mut watched = self.trunks.lock().expect("trunks");
                watched.retain(|id, w| {
                    let same = wanted.get(id) == Some(&w.settings);
                    if !same {
                        w.task.abort();
                        self.svc.trunking.status.remove(*id);
                    }
                    same
                });
                for (id, settings) in wanted {
                    watched.entry(id).or_insert_with(|| {
                        let token = message::rand_tag();
                        let task = tokio::spawn(self.clone().watch(id, settings.clone(), token.clone()));
                        Watched { addrs: Vec::new(), token, settings, task: task.abort_handle() }
                    });
                }
            }
            // Cheap: the table is only read again when it has changed.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Leave all of them alone.
    pub(super) fn forget_trunks(&self) {
        self.trunks.lock().expect("trunks").drain().for_each(|(_, w)| w.task.abort());
        self.links.lock().expect("links").clear();
    }

    async fn watch(self: Arc<Self>, id: Uuid, (address, login): (String, Option<(String, String)>), token: String) {
        // One login is one SIP registration throughout: the same Call-ID, counting up.
        let call_id = format!("{}@{}", message::rand_tag(), self.cfg.media_ip);
        let mut cseq = 0;
        let mut login_due = tokio::time::Instant::now();
        let mut missed = 0u32;
        let mut status = LineStatus::default();
        loop {
            let flow = self.flow_to(&address).await;
            let mut addrs = self.machines_of(&address).await; // any of them may call us
            if let (Some(flow), Some(w)) = (&flow, self.trunks.lock().expect("trunks").get_mut(&id)) {
                addrs.push(flow.peer());
                w.addrs = addrs;
            }
            let mut answered = false;
            if let Some(flow) = &flow {
                match &login {
                    Some(login) if tokio::time::Instant::now() >= login_due => {
                        let (said, again) = self.log_in(flow, &address, login, &token, &call_id, &mut cseq).await;
                        answered = !matches!(said, Login::NoAnswer);
                        status.login = said;
                        login_due = tokio::time::Instant::now() + again;
                    }
                    _ => answered = self.ping(flow, &address).await,
                }
            }
            if answered && missed > 1 {
                login_due = tokio::time::Instant::now(); // it may have forgotten us
            }
            missed = if answered { 0 } else { missed + 1 };
            if missed > 1 {
                self.try_another_machine(&address);
                login_due = tokio::time::Instant::now(); // it does not know us yet
            }
            status.answering = match missed {
                0 => true,
                // One lost packet is not an outage.
                1 => status.answering,
                _ => false,
            };
            status.problem = match (&flow, status.answering) {
                (None, _) => Some(format!("{address} cannot be reached; is the address right?")),
                (_, false) => Some(format!("{address} is not answering")),
                _ => None,
            };
            self.svc.trunking.status.set(id, status.clone());
            if missed != 1 {
                let health = if status.answering { GatewayHealth::Online } else { GatewayHealth::Offline };
                match self.svc.trunking.observe_health(self.cfg.tenant, id, health).await {
                    Ok(true) => {
                        self.svc.table.invalidate();
                        tracing::warn!(gateway = %address, ?health, "trunk health changed");
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "cannot record a trunk's health"),
                }
            }
            let next = if missed == 0 { EVERY } else { RETRY };
            let next = login.is_some().then_some(login_due).map_or(next, |due| {
                due.saturating_duration_since(tokio::time::Instant::now()).clamp(Duration::from_secs(1), next)
            });
            tokio::time::sleep(next).await;
        }
    }

    /// Whether a gateway answers at all.
    async fn ping(self: &Arc<Self>, flow: &Responder, address: &str) -> bool {
        let host = host_of(address);
        let branch = message::branch();
        let req = message::request(
            "OPTIONS",
            &format!("sip:{host}"),
            &[
                ("Via", self.via(flow, &branch)),
                ("From", format!("<sip:commos@{}>;tag={}", self.ip_towards(flow), message::rand_tag())),
                ("To", format!("<sip:{host}>")),
                ("Call-ID", message::rand_tag()),
                ("CSeq", "1 OPTIONS".into()),
                ("Contact", self.contact("commos", flow)),
            ],
            None,
        );
        self.transact(flow, &branch, &req).await.is_some()
    }

    /// Register with a carrier. Returns how it went and when to do it again.
    async fn log_in(
        self: &Arc<Self>,
        flow: &Responder,
        address: &str,
        (user, pass): &(String, String),
        token: &str,
        call_id: &str,
        cseq: &mut u32,
    ) -> (Login, Duration) {
        let host = host_of(address);
        let uri = format!("sip:{host}");
        let own = self.contact(user, flow);
        let contact = format!("{};{TOKEN}={token}>", own.trim_end_matches('>'));
        let mut auth: Option<(&'static str, String)> = None;
        let mut expires = EXPIRES;
        let from = format!("<sip:{user}@{host}>;tag={}", message::rand_tag());
        for _ in 0..4 {
            *cseq += 1;
            let branch = message::branch();
            let mut headers = vec![
                ("Via", self.via(flow, &branch)),
                ("From", from.clone()),
                ("To", format!("<sip:{user}@{host}>")),
                ("Call-ID", call_id.to_string()),
                ("CSeq", format!("{cseq} REGISTER")),
                ("Contact", contact.clone()),
                ("Expires", expires.to_string()),
            ];
            headers.extend(auth.clone());
            let req = message::request("REGISTER", &uri, &headers, None);
            let Some(resp) = self.transact(flow, &branch, &req).await else {
                return (Login::NoAnswer, RETRY);
            };
            let status = resp.status().unwrap_or(500);
            match status {
                200..=299 => {
                    let granted = granted_expiry(&resp, token).unwrap_or(expires).clamp(30, 86_400);
                    return (Login::Ok, Duration::from_secs(granted * 3 / 4));
                }
                // Asked for too short a time.
                423 => match resp.header("Min-Expires").and_then(|v| v.trim().parse().ok()) {
                    Some(min) if min > expires => expires = min,
                    _ => return (Login::Refused(status), Duration::from_secs(120)),
                },
                401 | 407 => {
                    let stale = resp
                        .header(if status == 401 { "WWW-Authenticate" } else { "Proxy-Authenticate" })
                        .is_some_and(|h| h.to_ascii_lowercase().contains("stale=true"));
                    match uac::answer_challenge(&resp, "REGISTER", &uri, user, pass) {
                        Some(a) if auth.is_none() || stale => auth = Some(a),
                        // The password is wrong. Asking often can get an address blocked.
                        _ => return (Login::Refused(status), Duration::from_secs(300)),
                    }
                }
                _ => return (Login::Refused(status), Duration::from_secs(120)),
            }
        }
        (Login::Refused(401), Duration::from_secs(300))
    }

    /// Whether a request comes from one of our carriers.
    pub(super) async fn is_carrier(&self, msg: &SipMessage, src: SocketAddr) -> bool {
        let table = self.svc.table.get().await;
        if table.trunks.iter().flat_map(|t| t.accept_from()).any(|r| crate::net::in_range(&src.ip(), r)) {
            return true;
        }
        let watched = self.trunks.lock().expect("trunks");
        let by_token = msg.request_uri().and_then(|u| message::find_param(u, TOKEN));
        watched.values().any(|w| {
                by_token.as_deref() == Some(&w.token)
                    || w.addrs.iter().any(|a| {
                        // Carriers call from any port. On our own network a whole address is not
                        // proof enough: a phone could share it.
                        *a == src || (a.ip() == src.ip() && !crate::net::is_trusted_ip(&a.ip()))
                    })
        })
    }

    /// Whether one of our carriers is at `ip`.
    pub(super) fn has_carrier_at(&self, ip: IpAddr) -> bool {
        self.trunks.lock().expect("trunks").values().any(|w| w.addrs.iter().any(|a| a.ip() == ip))
            || self.svc.table.last().trunks.iter().flat_map(|t| t.accept_from()).any(|r| crate::net::in_range(&ip, r))
    }

    /// Which of our numbers a carrier's call is for: they put it in different places.
    pub(super) async fn number_called(&self, msg: &SipMessage) -> Option<(String, String)> {
        let table = self.svc.table.get().await;
        let places = [
            msg.request_uri().map(str::to_string),
            msg.header("P-Called-Party-ID").and_then(extract_uri),
            msg.header("To").and_then(extract_uri),
        ];
        for user in places.iter().flatten().filter_map(|u| user_part(u)) {
            let e164 = crate::control::dialplan::normalize_e164(user, &self.cfg.default_cc);
            let plain = format!("+{}", user.trim_start_matches('+'));
            for n in e164.into_iter().chain([plain]) {
                if let Some(dest) = table.dids.get(&n) {
                    return Some((n, dest.clone()));
                }
            }
        }
        None
    }

    /// The address to give somebody reached over `flow`: ours, unless they are out on the internet
    /// and we have been told how we look from there.
    pub(super) fn ip_towards(&self, flow: &Responder) -> IpAddr {
        match self.cfg.external_ip {
            Some(ip) if !crate::net::is_trusted_ip(&flow.peer().ip()) => ip,
            _ => self.cfg.media_ip,
        }
    }
}

/// The host (and port) of a gateway's address, however it was written.
pub(super) fn host_of(address: &str) -> &str {
    let a = address.trim().trim_start_matches("sips:").trim_start_matches("sip:");
    let a = a.rsplit_once('@').map_or(a, |(_, h)| h);
    a.split([';', '?', '>']).next().unwrap_or(a)
}

/// How long a registration was granted for: said on our Contact, or for all of them.
fn granted_expiry(resp: &SipMessage, token: &str) -> Option<u64> {
    let ours = resp.header_all("Contact").into_iter().flat_map(|c| c.split(',')).find(|c| c.contains(token));
    ours.and_then(|c| message::find_param(c.rsplit('>').next().unwrap_or(c), "expires"))
        .or_else(|| resp.header("Expires").map(str::to_string))
        .and_then(|v| v.trim().parse().ok())
}
