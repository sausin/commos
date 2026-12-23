//! One party's side of the signalling: the identifiers a SIP dialog is made of, and the requests
//! sent within it.

use super::*;
use tokio::sync::Notify;

/// Identifies a party to its call's task.
pub(super) type PartyId = u64;

pub(super) struct Dialog {
    pub id: PartyId,
    pub call_id: String,
    st: Mutex<State>,
    /// Signalled when the party confirms our answer with an ACK.
    pub confirmed: Notify,
    /// One of our own phones, which may transfer its calls.
    pub internal: std::sync::atomic::AtomicBool,
}

struct State {
    flow: Responder,
    /// `From` and `To` of requests we send.
    local: String,
    remote: String,
    /// The party's Contact.
    target: String,
    /// Proxies to go through (loose routing), nearest first.
    route: Vec<String>,
    cseq: u32,
    gone: bool,
    /// The task running the call this party is in.
    events: Option<mpsc::UnboundedSender<Event>>,
    /// The CSeq of the INVITE we answered last, and what we answered, to answer it again if it
    /// is repeated.
    invite_cseq: Option<u32>,
    last_response: Option<String>,
    /// Our ACK, to send again if the party repeats its answer.
    ack: Option<String>,
    /// The session description we sent last, and how many we have sent.
    sdp: String,
    sdp_version: u32,
}

/// For logs.
impl std::fmt::Debug for Dialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dialog({})", self.call_id)
    }
}

impl Dialog {
    pub fn new(call_id: String, flow: Responder, local: String, remote: String, target: String) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Dialog {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            call_id,
            st: Mutex::new(State {
                flow,
                local,
                remote,
                target,
                route: Vec::new(),
                cseq: 0,
                gone: false,
                events: None,
                invite_cseq: None,
                last_response: None,
                ack: None,
                sdp: String::new(),
                sdp_version: 0,
            }),
            confirmed: Notify::new(),
            internal: Default::default(),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().expect("dialog")
    }

    /// The dialog an incoming INVITE sets up, answering with `tag`.
    pub fn from_invite(msg: &SipMessage, resp: &Responder, tag: &str, own_uri: &str) -> Self {
        let src = resp.peer();
        let local = match msg.header("To") {
            Some(to) => format!("{to};tag={tag}"),
            None => format!("{own_uri};tag={tag}"),
        };
        let remote = msg.header("From").map_or_else(|| format!("<sip:{src}>"), str::to_string);
        let target = msg
            .header("Contact")
            .and_then(extract_uri)
            .or_else(|| extract_uri(&remote))
            .unwrap_or_else(|| format!("sip:{src}"));
        let call_id = msg.call_id().unwrap_or_default().to_string();
        let d = Dialog::new(call_id, resp.clone(), local, remote, target);
        {
            let mut st = d.st();
            st.route = msg.header_all("Record-Route").iter().flat_map(|r| split_routes(r)).collect();
            st.invite_cseq = msg.cseq_parts().map(|(n, _)| n);
        }
        d
    }

    /// Route this party's signalling to a call's task. If they have already gone, say so at once.
    pub fn attach(&self, events: &mpsc::UnboundedSender<Event>) {
        let mut st = self.st();
        st.events = Some(events.clone());
        if st.gone {
            let _ = events.send(Event::Gone(self.id));
        }
    }

    pub fn tell(&self, event: Event) {
        if let Some(tx) = &self.st().events {
            let _ = tx.send(event);
        }
    }

    /// Mark the dialog over. Returns whether it was not already.
    pub fn end(&self) -> bool {
        !std::mem::replace(&mut self.st().gone, true)
    }

    pub fn is_gone(&self) -> bool {
        self.st().gone
    }

    pub fn flow(&self) -> Responder {
        self.st().flow.clone()
    }

    /// Record what the party's 2xx told us: its tag, Contact and route.
    pub fn answered(&self, resp: &SipMessage, cseq: u32) {
        let mut st = self.st();
        st.cseq = st.cseq.max(cseq);
        if let Some(to) = resp.header("To") {
            st.remote = to.to_string();
        }
        if let Some(uri) = resp.header("Contact").and_then(extract_uri) {
            st.target = uri;
        }
        // The way there is settled by the first answer (RFC 3261 §12.2). It is recorded in the order
        // the request travelled; we need it from our end.
        if st.ack.is_none() && st.invite_cseq.is_none() {
            st.route = resp.header_all("Record-Route").iter().flat_map(|r| split_routes(r)).collect();
            st.route.reverse();
        }
    }

    pub fn set_flow(&self, flow: Responder) {
        self.st().flow = flow;
    }

    /// The To (with its tag) we use in responses to this party.
    pub fn local(&self) -> String {
        self.st().local.clone()
    }

    /// The request URI and fixed headers of an INVITE within the dialog.
    pub fn invite_headers(&self) -> (String, Vec<(&'static str, String)>) {
        let st = self.st();
        let mut h = vec![
            ("From", st.local.clone()),
            ("To", st.remote.clone()),
            ("Call-ID", self.call_id.clone()),
        ];
        h.extend(st.route.iter().map(|r| ("Route", r.clone())));
        (st.target.clone(), h)
    }

    /// Remember a response to an INVITE.
    pub fn responded(&self, response: &str) {
        self.st().last_response = Some(response.to_string());
    }

    /// If `msg` repeats the INVITE we last dealt with, what to do: `Some(Some(response))` to say
    /// it again, `Some(None)` if there is nothing to say yet.
    pub fn repeats(&self, msg: &SipMessage) -> Option<Option<String>> {
        let st = self.st();
        let seq = msg.cseq_parts().map(|(n, _)| n);
        (seq.is_some() && seq == st.invite_cseq).then(|| st.last_response.clone())
    }

    /// Note a re-INVITE, so that a repeat of it is recognised.
    pub fn reinvited(&self, msg: &SipMessage) {
        let mut st = self.st();
        st.invite_cseq = msg.cseq_parts().map(|(n, _)| n);
        st.last_response = None;
        if let Some(uri) = msg.header("Contact").and_then(extract_uri) {
            st.target = uri;
        }
    }

    pub fn acked(&self, ack: &SipMessage) {
        let st = self.st();
        if ack.cseq_parts().map(|(n, _)| n) == st.invite_cseq {
            self.confirmed.notify_one();
        }
    }

    /// Our tag and theirs, as they appear in requests the party sends us.
    pub fn tags(&self) -> (String, String) {
        let st = self.st();
        let tag = |h: &str| message::find_param(h, "tag").unwrap_or_default();
        (tag(&st.local), tag(&st.remote))
    }

    /// Whether `msg` really comes from this party: knowing a Call-ID is not enough to end or move
    /// somebody's call.
    pub fn sent(&self, msg: &SipMessage) -> bool {
        let (ours, theirs) = self.tags();
        msg.to_tag().unwrap_or_default() == ours && msg.from_tag().unwrap_or_default() == theirs
    }

    /// The number at the far end of the call, as this party knows it.
    pub fn peer_number(&self) -> String {
        extract_uri(&self.st().local).as_deref().and_then(user_part).unwrap_or_default().to_string()
    }

    pub fn set_ack(&self, ack: String) {
        self.st().ack = Some(ack);
    }

    pub fn ack(&self) -> Option<(Responder, String)> {
        let st = self.st();
        Some((st.flow.clone(), st.ack.clone()?))
    }

    pub fn sdp(&self) -> String {
        self.st().sdp.clone()
    }

    /// Keep `sdp` as what we sent last, numbering its version (RFC 3264 §8: a changed description
    /// has a higher one).
    pub fn sending_sdp(&self, sdp: &str) -> String {
        let mut st = self.st();
        st.sdp_version += 1;
        st.sdp = sdp.replacen("o=commos 0 0 ", &format!("o=commos 0 {} ", st.sdp_version), 1);
        st.sdp.clone()
    }

    pub fn next_cseq(&self) -> u32 {
        let mut st = self.st();
        st.cseq += 1;
        st.cseq
    }

    /// Build a request within the dialog. `via` identifies the transaction.
    pub fn request(
        &self,
        method: &str,
        cseq: u32,
        via: String,
        extra: &[(&str, String)],
        body: Option<(&str, &str)>,
    ) -> String {
        let st = self.st();
        let mut headers = vec![
            ("Via", via),
            ("From", st.local.clone()),
            ("To", st.remote.clone()),
            ("Call-ID", self.call_id.clone()),
            ("CSeq", format!("{cseq} {method}")),
        ];
        headers.extend(st.route.iter().map(|r| ("Route", r.clone())));
        headers.extend_from_slice(extra);
        message::request(method, &st.target, &headers, body)
    }

    /// The URI the next request should be sent towards: the nearest proxy, or the party itself.
    pub fn next_hop(&self) -> String {
        let st = self.st();
        st.route.first().and_then(|r| extract_uri(r)).unwrap_or_else(|| st.target.clone())
    }
}

/// The entries of a `Record-Route` header, which may hold several.
fn split_routes(value: &str) -> Vec<String> {
    value.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

impl SipServer {
    pub(super) fn track(&self, d: &Arc<Dialog>) {
        self.dialogs.lock().expect("dialogs").insert(d.call_id.clone(), d.clone());
    }

    /// [`Self::track`], unless the same INVITE is already being handled.
    pub(super) fn track_new(&self, d: &Arc<Dialog>) -> bool {
        let mut dialogs = self.dialogs.lock().expect("dialogs");
        if let Some(old) = dialogs.get(&d.call_id) {
            if old.st().invite_cseq == d.st().invite_cseq {
                return false;
            }
        }
        dialogs.insert(d.call_id.clone(), d.clone());
        true
    }

    pub(super) fn forget(&self, d: &Dialog) {
        let mut dialogs = self.dialogs.lock().expect("dialogs");
        // A later call may have reused the Call-ID.
        if dialogs.get(&d.call_id).is_some_and(|x| x.id == d.id) {
            dialogs.remove(&d.call_id);
        }
    }

    /// Hang up on a party. Returns at once; the BYE is repeated in the background until answered.
    pub(super) fn bye(self: &Arc<Self>, d: &Arc<Dialog>) {
        if !d.end() {
            return;
        }
        self.forget(d);
        let (server, d) = (self.clone(), d.clone());
        tokio::spawn(async move {
            if server.request_in(&d, "BYE", &[], None).await.is_none() {
                tracing::debug!(call_id = %d.call_id, "BYE was not answered");
            }
        });
    }

    /// Send a request (other than INVITE) within a dialog and wait for its final response.
    pub(super) async fn request_in(
        self: &Arc<Self>,
        d: &Dialog,
        method: &str,
        extra: &[(&str, String)],
        body: Option<(&str, &str)>,
    ) -> Option<SipMessage> {
        let flow = d.flow();
        let branch = message::branch();
        let req = d.request(method, d.next_cseq(), self.via(&flow, &branch), extra, body);
        self.transact(&flow, &branch, &req).await
    }
}
