//! Requests CommOS sends, and waiting for the answers (RFC 3261 §17.1).

use super::*;
use crate::sip::digest;

/// A request awaiting responses. Dropping it stops listening for them.
pub(super) struct Txn {
    server: Arc<SipServer>,
    branch: String,
    rx: mpsc::UnboundedReceiver<SipMessage>,
}

impl Drop for Txn {
    fn drop(&mut self) {
        self.server.waiting.lock().expect("transactions").remove(&self.branch);
    }
}

/// An INVITE to send.
pub(super) struct Invite {
    pub flow: Responder,
    pub uri: String,
    /// `From`, `To`, `Call-ID`, `Contact` and anything else that stays the same if it has to be
    /// sent again with credentials.
    pub headers: Vec<(&'static str, String)>,
    pub cseq: u32,
    pub sdp: String,
    /// Username and password, if we are challenged for them.
    pub creds: Option<(String, String)>,
    /// How long to let it ring.
    pub ring: Duration,
    /// How long to wait for any sign of life. A phone that has lost power, or a carrier that is
    /// down, does not even say "trying".
    pub no_reply: Duration,
}

pub(super) enum Failure {
    Refused(u16),
    NoAnswer,
    /// Nothing came back at all.
    Silent,
}

impl SipServer {
    pub(super) fn via(&self, flow: &Responder, branch: &str) -> String {
        message::via(flow.transport(), self.sip_addr(flow), branch)
    }

    pub(super) fn expect(self: &Arc<Self>, branch: &str) -> Txn {
        let (tx, rx) = mpsc::unbounded_channel();
        self.waiting.lock().expect("transactions").insert(branch.to_string(), tx);
        Txn { server: self.clone(), branch: branch.to_string(), rx }
    }

    /// A response arrived: pass it to whoever is waiting. One nobody is waiting for is a repeat of
    /// an answer whose ACK was lost, so acknowledge it again or it will go on being repeated.
    pub(super) async fn on_response(&self, resp: &Responder, msg: SipMessage) {
        let status = msg.status().unwrap_or(0);
        let is_invite = msg.cseq_parts().is_some_and(|(_, m)| m.eq_ignore_ascii_case("INVITE"));
        // Look up without holding the lock across anything else.
        let waiting = msg
            .via_branch()
            .and_then(|b| self.waiting.lock().expect("transactions").get(&b).cloned());
        let Some(tx) = waiting else {
            if is_invite && (200..300).contains(&status) {
                if let Some((flow, ack)) = self.dialog_of(&msg).and_then(|d| d.ack()) {
                    let _ = flow.send(ack.as_bytes()).await;
                }
            } else if is_invite && status >= 300 {
                if let Some(uri) = msg.header("To").and_then(extract_uri) {
                    let _ = resp.send(ack_refusal(&msg, &uri).as_bytes()).await;
                }
            }
            return;
        };
        let _ = tx.send(msg);
    }

    /// Send a request other than INVITE, repeating it until it is answered. Returns the final
    /// response, or `None` if there was none in time.
    pub(super) async fn transact(self: &Arc<Self>, flow: &Responder, branch: &str, req: &str) -> Option<SipMessage> {
        let mut txn = self.expect(branch);
        flow.send(req.as_bytes()).await.ok()?;
        let deadline = tokio::time::sleep(NON_INVITE_TIMEOUT);
        tokio::pin!(deadline);
        let mut interval = T1;
        loop {
            tokio::select! {
                _ = &mut deadline => return None,
                _ = tokio::time::sleep(interval), if flow.is_datagram() => {
                    let _ = flow.send(req.as_bytes()).await;
                    interval = (interval * 2).min(T2);
                }
                m = txn.rx.recv() => {
                    let m = m?;
                    if m.status().is_some_and(|s| s >= 200) {
                        return Some(m);
                    }
                }
            }
        }
    }

    /// Send an INVITE and wait for the outcome, answering a digest challenge if there are
    /// credentials. Returns the 2xx and the CSeq it answers; the caller must ACK it.
    ///
    /// **Dropping the returned future calls the INVITE off**, so the phone stops ringing — which is
    /// all it takes to give up when the caller hangs up, or somebody else in the group answers.
    pub(super) async fn invite(
        self: &Arc<Self>,
        mut inv: Invite,
        mut on_progress: impl FnMut(&SipMessage),
    ) -> Result<(SipMessage, u32), Failure> {
        let mut auth: Option<(&'static str, String)> = None;
        loop {
            let branch = message::branch();
            let mut headers = vec![("Via", self.via(&inv.flow, &branch)), ("CSeq", format!("{} INVITE", inv.cseq))];
            headers.extend(inv.headers.iter().cloned());
            headers.extend(auth.clone());
            let req = message::request("INVITE", &inv.uri, &headers, Some(("application/sdp", &inv.sdp)));
            headers.retain(|(n, _)| !matches!(*n, "Contact" | "CSeq") && !n.ends_with("uthorization"));

            // From the moment it is sent until it is settled, giving up means cancelling.
            let mut pending = Pending(Some(Unsettled {
                txn: self.expect(&branch),
                flow: inv.flow.clone(),
                uri: inv.uri.clone(),
                headers,
                cseq: inv.cseq,
                provisional: false,
            }));
            if inv.flow.send(req.as_bytes()).await.is_err() {
                pending.0 = None;
                return Err(Failure::Silent);
            }
            let mut provisional = false;
            let ring = tokio::time::sleep(inv.ring);
            let no_reply = tokio::time::sleep(inv.no_reply);
            tokio::pin!(ring, no_reply);
            let mut interval = T1;
            let resp = loop {
                tokio::select! {
                    _ = &mut ring => return Err(Failure::NoAnswer),
                    _ = &mut no_reply, if !provisional => return Err(Failure::Silent),
                    _ = tokio::time::sleep(interval), if !provisional && inv.flow.is_datagram() => {
                        let _ = inv.flow.send(req.as_bytes()).await;
                        interval *= 2;
                    }
                    m = pending.recv() => {
                        let Some(m) = m else { return Err(Failure::Silent) };
                        match m.status() {
                            Some(100..=199) => {
                                provisional = true;
                                if let Some(p) = &mut pending.0 {
                                    p.provisional = true;
                                }
                                on_progress(&m);
                            }
                            _ => break m,
                        }
                    }
                }
            };
            pending.0 = None;
            let status = resp.status().unwrap_or(500);
            if (200..300).contains(&status) {
                return Ok((resp, inv.cseq));
            }
            let _ = inv.flow.send(ack_refusal(&resp, &inv.uri).as_bytes()).await;

            auth = match &inv.creds {
                Some((user, pass)) if auth.is_none() => answer_challenge(&resp, "INVITE", &inv.uri, user, pass),
                _ => None,
            };
            if auth.is_none() {
                return Err(Failure::Refused(status));
            }
            inv.cseq += 1;
        }
    }
}

/// Calls off the INVITE inside it, if there still is one, when dropped.
struct Pending(Option<Unsettled>);

/// An INVITE that has been sent and not settled.
struct Unsettled {
    txn: Txn,
    flow: Responder,
    uri: String,
    headers: Vec<(&'static str, String)>,
    cseq: u32,
    /// Whether they have said anything yet. Until they have, a CANCEL would be meaningless to them
    /// (RFC 3261 §9.1).
    provisional: bool,
}

impl Pending {
    async fn recv(&mut self) -> Option<SipMessage> {
        self.0.as_mut()?.txn.rx.recv().await
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let (Some(p), Ok(rt)) = (self.0.take(), tokio::runtime::Handle::try_current()) {
            rt.spawn(p.call_off());
        }
    }
}

impl Unsettled {
    async fn call_off(mut self) {
        let cancel = {
            let mut h = self.headers.clone();
            h.push(("CSeq", format!("{} CANCEL", self.cseq)));
            message::request("CANCEL", &self.uri, &h, None)
        };
        let deadline = tokio::time::sleep(INVITE_LIFETIME);
        tokio::pin!(deadline);
        let mut interval = T1;
        if self.provisional {
            let _ = self.flow.send(cancel.as_bytes()).await;
        }
        loop {
            tokio::select! {
                _ = &mut deadline => return,
                _ = tokio::time::sleep(interval), if self.provisional && self.flow.is_datagram() => {
                    let _ = self.flow.send(cancel.as_bytes()).await;
                    interval = (interval * 2).min(T2);
                }
                m = self.txn.rx.recv() => {
                    let Some(m) = m else { return };
                    if !m.cseq_parts().is_some_and(|(_, m)| m.eq_ignore_ascii_case("INVITE")) {
                        continue; // the answer to the CANCEL itself
                    }
                    match m.status().unwrap_or(0) {
                        100..=199 if !self.provisional => {
                            self.provisional = true;
                            let _ = self.flow.send(cancel.as_bytes()).await;
                        }
                        100..=199 => {}
                        200..=299 => {
                            // They picked up at the same instant. Accept, then hang up.
                            self.answer_and_hang_up(&m).await;
                            return;
                        }
                        _ => {
                            let _ = self.flow.send(ack_refusal(&m, &self.uri).as_bytes()).await;
                            return;
                        }
                    }
                }
            }
        }
    }

    async fn answer_and_hang_up(&self, resp: &SipMessage) {
        let get = |n: &str| self.headers.iter().find(|(h, _)| *h == n).map(|(_, v)| v.clone()).unwrap_or_default();
        let d = Arc::new(Dialog::new(
            get("Call-ID"),
            self.flow.clone(),
            get("From"),
            get("To"),
            self.uri.clone(),
        ));
        self.txn.server.accept(&d, resp, self.cseq).await;
        self.txn.server.bye(&d);
    }
}

impl SipServer {
    /// Acknowledge a party's 2xx, completing the dialog.
    pub(super) async fn accept(&self, d: &Dialog, resp: &SipMessage, cseq: u32) {
        d.answered(resp, cseq);
        let flow = self.flow_towards(&d.flow(), &d.next_hop()).await;
        d.set_flow(flow.clone());
        let ack = d.request("ACK", cseq, self.via(&flow, &message::branch()), &[], None);
        let _ = flow.send(ack.as_bytes()).await;
        d.set_ack(ack);
    }

    /// How to reach `uri`, for a party we have reached through `known`. Normally at the address in
    /// the URI, but a private address given by somebody who is not on a private network is one
    /// their router has not translated; keep to the path that works.
    pub(super) async fn flow_towards(&self, known: &Responder, uri: &str) -> Responder {
        let Responder::Udp { socket, dst } = known else { return known.clone() };
        match resolve_contact_addr(uri).await {
            Some(addr) if crate::net::is_trusted_ip(&addr.ip()) && !crate::net::is_trusted_ip(&dst.ip()) => {
                known.clone()
            }
            Some(addr) => Responder::Udp { socket: socket.clone(), dst: addr },
            None => known.clone(),
        }
    }

    /// The machines that take a carrier's calls, if DNS lists them; the one to use comes first.
    pub(super) async fn machines_of(&self, address: &str) -> Vec<SocketAddr> {
        match service_of(address) {
            Some(name) => self.srv.find(&name).await,
            None => Vec::new(),
        }
    }

    /// The machine in use does not answer: use the next, if there is one.
    pub(super) fn try_another_machine(&self, address: &str) {
        if let Some(name) = service_of(address) {
            self.srv.failed(&name);
        }
    }

    /// How to reach a carrier: over UDP, unless its address says `;transport=tcp` or `tls`, or starts
    /// with `sips:`. A connection is kept, and made again when it has been lost.
    pub(super) async fn flow_to(self: &Arc<Self>, address: &str) -> Option<Responder> {
        let Some(wire) = wire_of(address) else {
            let addr = match self.machines_of(address).await.first() {
                Some(a) => *a,
                None => resolve_contact_addr(address).await?,
            };
            return self.udp_to(addr);
        };
        let open = self.links.lock().expect("links").get(address).map(|l| l.flow.clone());
        if let Some(flow @ Responder::Stream { tx, .. }) = &open {
            if !tx.is_closed() {
                return Some(flow.clone());
            }
        }
        let host = trunks::host_of(address);
        let with_port = match wire {
            Wire::Tls if !has_port(host) => format!("{host}:5061"),
            _ => host.to_string(),
        };
        let addr = match self.machines_of(address).await.first() {
            Some(a) => *a,
            None => resolve_contact_addr(&with_port).await?,
        };
        let name = host.rsplit_once(':').filter(|_| has_port(host)).map_or(host, |(h, _)| h);
        let connecting = crate::sip::stream::connect(&self.svc.tls, addr, name, wire);
        let stream = match tokio::time::timeout(NON_INVITE_TIMEOUT, connecting).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                tracing::warn!(gateway = %address, error = %e, "cannot connect to a trunk");
                self.try_another_machine(address);
                return None;
            }
            Err(_) => {
                self.try_another_machine(address);
                return None;
            }
        };
        let (tx, rx) = crate::sip::stream::queue();
        let flow = Responder::Stream { tx, peer: addr, wire };
        let (server, resp) = (Arc::downgrade(self), flow.clone());
        // What arrives on it is for us, whoever else shares this box.
        let task = tokio::spawn(crate::sip::stream::converse(stream, rx, None, move |m| {
            received(server.clone(), resp.clone(), m)
        }));
        let link = Link { flow: flow.clone(), task: task.abort_handle() };
        self.links.lock().expect("links").insert(address.to_string(), link);
        Some(flow)
    }

    /// A flow to a UDP address, from the SIP port.
    pub(super) fn udp_to(&self, dst: SocketAddr) -> Option<Responder> {
        Some(Responder::Udp { socket: self.udp.get()?.clone(), dst })
    }
}

/// A connection to a carrier, for as long as this exists.
pub(super) struct Link {
    flow: Responder,
    task: tokio::task::AbortHandle,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Deal with what a carrier says on a connection of ours. Boxed, because that can lead to connecting.
fn received(
    server: std::sync::Weak<SipServer>,
    resp: Responder,
    m: Vec<u8>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>> {
    Box::pin(async move {
        match (server.upgrade(), message::parse(&m)) {
            (Some(server), Ok(m)) => server.dispatch(&resp, m).await,
            _ => Ok(()),
        }
    })
}

/// What an address asks to be reached over, if not UDP.
fn wire_of(address: &str) -> Option<Wire> {
    let a = address.trim().trim_start_matches('<').to_ascii_lowercase();
    match message::find_param(&a, "transport").as_deref() {
        Some("tls") => Some(Wire::Tls),
        Some("tcp") => Some(Wire::Tcp),
        Some("udp") => None,
        _ => a.starts_with("sips:").then_some(Wire::Tls),
    }
}

/// The DNS name that lists the machines behind a carrier's address, unless the address says exactly where
/// it is.
fn service_of(address: &str) -> Option<String> {
    let host = trunks::host_of(address).trim();
    if host.is_empty() || has_port(host) || host.starts_with('[') || host.parse::<IpAddr>().is_ok() {
        return None;
    }
    let service = match wire_of(address) {
        None => "_sip._udp",
        Some(Wire::Tls) => "_sips._tcp",
        Some(_) => "_sip._tcp",
    };
    Some(format!("{service}.{}", host.to_ascii_lowercase()))
}

fn has_port(host: &str) -> bool {
    host.rsplit_once(':').is_some_and(|(h, p)| p.parse::<u16>().is_ok() && (!h.contains(':') || h.ends_with(']')))
}

/// The header that answers a digest challenge, if `resp` is one.
pub(super) fn answer_challenge(
    resp: &SipMessage,
    method: &str,
    uri: &str,
    user: &str,
    pass: &str,
) -> Option<(&'static str, String)> {
    let (challenge, answer) = match resp.status()? {
        401 => ("WWW-Authenticate", "Authorization"),
        407 => ("Proxy-Authenticate", "Proxy-Authorization"),
        _ => return None,
    };
    let c = resp.header_all(challenge).into_iter().find_map(digest::parse_challenge)?;
    Some((answer, digest::authorization_value(user, pass, method, uri, &c, &message::rand_tag())))
}

/// The ACK for a refused INVITE, which belongs to the INVITE's own transaction (RFC 3261
/// §17.1.1.3): everything it needs is in the refusal.
fn ack_refusal(resp: &SipMessage, uri: &str) -> String {
    let get = |n: &str| resp.header(n).unwrap_or_default().to_string();
    let cseq = resp.cseq_parts().map_or(1, |(n, _)| n);
    message::request(
        "ACK",
        uri,
        &[
            ("Via", get("Via")),
            ("From", get("From")),
            ("To", get("To")),
            ("Call-ID", get("Call-ID")),
            ("CSeq", format!("{cseq} ACK")),
        ],
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_address_asks_for() {
        for (a, w) in [
            ("sip.example.com", None),
            ("sip.example.com:5080", None),
            ("sips:sip.example.com", Some(Wire::Tls)),
            ("sip.example.com;transport=TLS", Some(Wire::Tls)),
            ("sip:sip.example.com:5060;transport=tcp", Some(Wire::Tcp)),
            ("sip.example.com;transport=udp", None),
        ] {
            assert_eq!(wire_of(a), w, "{a}");
        }
        assert!(has_port("a.example:5061") && !has_port("a.example") && !has_port("2001:db8::1") && has_port("[::1]:5"));
    }
}
