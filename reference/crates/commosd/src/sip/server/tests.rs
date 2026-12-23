//! Whole calls, end to end: a server on loopback, with simulated phones and carriers that speak
//! real SIP and RTP over UDP.

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use crate::control::dest::Dest;
use crate::store::Doc;
use commos_core::common::EntityBase;
use commos_core::entities::document::{Conference, ConferenceState};
use crate::control::policy::PolicyLimits;
use crate::media::SipMedia;
use crate::objectstore::LocalObjectStore;
use crate::sip::moh::MohSource;
use crate::store::{MemStore, Tx};
use crate::control::routing::OriginateRequest;
use commos_core::entities::call::{Call as CallRecord, CallState, Direction};
use commos_core::entities::did::Did;
use commos_core::entities::extension::Extension;
use commos_core::entities::forwarding::{ForwardMode, Forwarding};
use commos_core::entities::gateway::Gateway;
use commos_core::entities::ring_group::{RingGroup, RingStrategy};
use commos_core::entities::route::Route;
use commos_core::entities::trunk::Trunk;
use commos_core::events::call_transferred::TransferType;

/// Everything a test needs to run a phone system.
struct Pbx {
    exchange: Arc<Exchange>,
    server: Arc<SipServer>,
    store: Arc<dyn Store>,
    tenant: Uuid,
    addr: SocketAddr,
}

struct Options {
    on_decline: OnDecline,
    voicemail: bool,
    international: bool,
    no_answer: Duration,
    tls: crate::tls::Client,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            on_decline: OnDecline::Busy,
            voicemail: true,
            international: false,
            no_answer: Duration::from_secs(1),
            tls: Default::default(),
        }
    }
}

impl Pbx {
    async fn new(o: Options) -> Pbx {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let tenant = Uuid::now_v7();
        let signal = crate::relay::RelaySignal::new();
        let dir = std::env::temp_dir().join(format!("commos-sip-{}", Uuid::now_v7()));
        let blob: Arc<dyn crate::objectstore::ObjectStore> = Arc::new(LocalObjectStore::new(&dir));
        let objects = ObjectService::new(blob.clone(), store.clone(), signal.clone());
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let policy = PolicyLimits { allow_international: o.international, max_concurrent_calls: Some(50) };
        let routing =
            Routing::new(store.clone(), Arc::new(SipMedia(commands)), signal.clone(), policy, "1");
        let registrations = RegistrationRegistry::new();
        let phones = crate::control::phones::Phones::new(store.clone(), routing.clone(), registrations.clone());
        let identities = crate::control::identities::Identities::new(store.clone(), routing.clone(), b"key");
        let door = Arc::new(crate::sip::door::Door::default());
        let server = Arc::new(SipServer::new(
            Settings {
                media_ip: "127.0.0.1".parse().unwrap(),
                external_ip: None,
                tenant,
                require_auth: false,
                realm: "test".into(),
                record_calls: false,
                voicemail_enabled: o.voicemail,
                on_decline: o.on_decline,
                no_answer: o.no_answer,
                default_cc: "1".into(),
                emergency_numbers: vec!["777".into()],
                srtp: true,
                trunk_srtp: false,
                sounds_dir: dir.join("none").display().to_string(),
                display_name_file: dir.join("none").display().to_string(),
                music_on_hold: true,
                timezone: None,
            },
            Services {
                registrations,
                phones,
                identities,
                routing,
                store: store.clone(),
                table: Arc::new(DialTable::new(store.clone(), tenant)),
                recordings: RecordingService::new(objects.clone(), blob, store.clone(), signal.clone()),
                voicemails: VoicemailService::new(objects.clone(), store.clone(), signal.clone()),
                ivrs: IvrService::new(store.clone(), signal.clone()),
                trunking: TrunkingService::new(store.clone(), signal.clone()),
                ringing: RingingService::new(store.clone(), signal.clone()),
                provisioning: Provisioning::new(store.clone(), signal),
                objects,
                moh: Arc::new(MohSource::load("/nonexistent")),
                door: door.clone(),
                tls: o.tls,
            },
        ));
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let exchange = Exchange::new(door, server.clone());
        tokio::spawn(exchange.clone().serve(Arc::new(socket)));
        tokio::spawn(exchange.clone().control_loop(commands_rx));
        Pbx { exchange, server, store, tenant, addr }
    }

    async fn commit(&self, tx: Tx) {
        self.store.commit(tx).await.unwrap();
        self.server.svc.table.invalidate();
    }

    async fn extension(&self, number: &str, dest: &str) {
        let route = Route::new(self.tenant, dest);
        let ext = Extension::new(self.tenant, number, route.base.id);
        self.commit(Tx { routes: vec![route], extensions: vec![ext], ..Default::default() }).await;
    }

    async fn did(&self, number: &str, dest: &str) {
        let trunks = self.store.list_trunks(self.tenant, 1, None).await.unwrap().items;
        let carrier = trunks.first().map_or_else(Uuid::now_v7, |t| t.carrier_id);
        let did = Did::new(self.tenant, number, carrier, dest);
        self.commit(Tx { dids: vec![did], ..Default::default() }).await;
    }

    async fn trunk(&self, to: &Phone, login: bool) {
        self.trunk_at(to.sip.local_addr().unwrap().to_string(), login).await;
    }

    async fn trunk_at(&self, address: String, login: bool) {
        let carrier = Uuid::now_v7();
        let gw = Gateway::new_sip(self.tenant, carrier, address);
        let mut trunk = Trunk::new(self.tenant, carrier);
        if login {
            trunk.auth = Some(serde_json::json!({"username": "acct", "password": "pw"}));
        }
        self.commit(Tx { gateways: vec![gw], trunks: vec![trunk], ..Default::default() }).await;
    }

    async fn phone(&self, user: &str) -> Phone {
        let p = Phone::new(user, self.addr).await;
        p.register().await;
        p
    }

    async fn calls(&self) -> Vec<CallRecord> {
        self.store.list_calls(self.tenant, 50, None).await.unwrap().items
    }

    /// Wait for the only call to reach `state`.
    async fn call_becomes(&self, state: CallState) -> CallRecord {
        for _ in 0..200 {
            let calls = self.calls().await;
            assert!(calls.len() <= 1, "one call was made, but {} are recorded", calls.len());
            if let Some(c) = calls.into_iter().find(|c| c.state == state) {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the call never became {state:?}: {:?}", self.calls().await);
    }
}

/// A phone, or a carrier.
struct Phone {
    user: String,
    /// Whose phone it is, as in `sip:200@domain`.
    domain: String,
    sip: UdpSocket,
    rtp: UdpSocket,
    server: SocketAddr,
}

/// A phone's side of a call.
#[derive(Clone)]
struct Line {
    call_id: String,
    /// `From` and `To` of requests this phone sends.
    local: String,
    remote: String,
    target: String,
    cseq: u32,
    audio: SocketAddr,
    /// The INVITE as sent, or the 200 as answered.
    said: String,
    branch: String,
}

const PATIENCE: Duration = Duration::from_secs(3);

impl Phone {
    async fn new(user: &str, server: SocketAddr) -> Phone {
        Phone {
            user: user.into(),
            domain: "127.0.0.1".into(),
            sip: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            rtp: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            server,
        }
    }

    fn contact(&self) -> String {
        format!("<sip:{}@{}>", self.user, self.sip.local_addr().unwrap())
    }

    fn sdp(&self, extra: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio {} RTP/AVP 0 8 101\r\na=rtpmap:101 telephone-event/8000\r\n{extra}",
            self.rtp.local_addr().unwrap().port()
        )
    }

    async fn send(&self, m: &str) {
        self.sip.send_to(m.as_bytes(), self.server).await.unwrap();
    }

    async fn try_recv(&self, wait: Duration) -> Option<SipMessage> {
        let mut buf = [0u8; 8192];
        let (n, _) = tokio::time::timeout(wait, self.sip.recv_from(&mut buf)).await.ok()?.unwrap();
        Some(message::parse(&buf[..n]).unwrap())
    }

    /// The next message that is not a repeat, or housekeeping.
    async fn recv(&self) -> SipMessage {
        self.try_recv(PATIENCE).await.unwrap_or_else(|| panic!("{} was sent nothing", self.user))
    }

    async fn expect(&self, method: &str) -> SipMessage {
        loop {
            let m = self.recv().await;
            if m.method() == Some(method) {
                return m;
            }
        }
    }

    async fn expect_status(&self, status: u16) -> SipMessage {
        loop {
            let m = self.recv().await;
            match m.status() {
                Some(s) if s == status => return m,
                Some(s) if s >= 200 && m.cseq_parts().unwrap().1 != "CANCEL" => {
                    panic!("{} expected {status}, got {s}", self.user)
                }
                _ => {}
            }
        }
    }

    async fn register(&self) {
        let via = message::via("UDP", self.sip.local_addr().unwrap(), &message::branch());
        self.send(&message::request(
            "REGISTER",
            &format!("sip:{}", self.domain),
            &[
                ("Via", via),
                ("From", format!("<sip:{}@{}>;tag=r", self.user, self.domain)),
                ("To", format!("<sip:{}@{}>", self.user, self.domain)),
                ("Call-ID", message::rand_tag()),
                ("CSeq", "1 REGISTER".into()),
                ("Contact", self.contact()),
                ("Expires", "300".into()),
            ],
            None,
        ))
        .await;
        self.expect_status(200).await;
    }

    async fn dial(&self, number: &str) -> Line {
        self.dial_with(number, &self.sdp("")).await
    }

    async fn dial_with(&self, number: &str, sdp: &str) -> Line {
        let mut line = Line {
            call_id: message::rand_tag(),
            local: format!("\"Phone {0}\" <sip:{0}@{1}>;tag={2}", self.user, self.domain, message::rand_tag()),
            remote: format!("<sip:{number}@{}>", self.domain),
            target: format!("sip:{number}@{}", self.server),
            cseq: 0,
            audio: self.server,
            said: String::new(),
            branch: String::new(),
        };
        self.request(&mut line, "INVITE", Some(("application/sdp", sdp))).await;
        line
    }

    async fn request(&self, line: &mut Line, method: &str, body: Option<(&str, &str)>) {
        if !matches!(method, "ACK" | "CANCEL") {
            line.cseq += 1;
        }
        if method != "CANCEL" {
            line.branch = message::branch();
        }
        let m = message::request(
            method,
            &line.target,
            &[
                ("Via", message::via("UDP", self.sip.local_addr().unwrap(), &line.branch)),
                ("From", line.local.clone()),
                ("To", line.remote.clone()),
                ("Call-ID", line.call_id.clone()),
                ("CSeq", format!("{} {method}", line.cseq)),
                ("Contact", self.contact()),
            ],
            body,
        );
        if method == "INVITE" {
            line.said = m.clone();
        }
        self.send(&m).await;
    }

    /// Wait to be answered, and acknowledge it.
    async fn connected(&self, line: &mut Line) {
        let ok = self.expect_status(200).await;
        line.remote = ok.header("To").unwrap().into();
        line.target = ok.contact_uri().unwrap();
        line.audio = sdp::media_address(std::str::from_utf8(ok.body()).unwrap()).unwrap();
        self.request(line, "ACK", None).await;
    }

    /// Wait to be refused with `status`, and acknowledge it.
    async fn refused(&self, line: &mut Line, status: u16) {
        let r = self.expect_status(status).await;
        line.remote = r.header("To").unwrap().into();
        self.request(line, "ACK", None).await;
    }

    async fn rings(&self) -> SipMessage {
        let invite = self.expect("INVITE").await;
        self.respond(&invite, 180, "").await;
        invite
    }

    async fn respond(&self, req: &SipMessage, status: u16, sdp: &str) -> String {
        let to = req.header("To").unwrap();
        let to = if to.contains("tag=") { to.to_string() } else { format!("{to};tag={}", self.user) };
        let mut r = format!("SIP/2.0 {status} X\r\n");
        for h in ["Via", "From", "Call-ID", "CSeq"] {
            r += &format!("{h}: {}\r\n", req.header(h).unwrap());
        }
        r += &format!("To: {to}\r\nContact: {}\r\nContent-Length: {}\r\n\r\n{sdp}", self.contact(), sdp.len());
        self.send(&r).await;
        r
    }

    /// Answer a call that is ringing.
    async fn pick_up(&self, invite: &SipMessage) -> Line {
        let said = self.respond(invite, 200, &self.sdp("")).await;
        self.expect("ACK").await;
        Line {
            call_id: invite.call_id().unwrap().into(),
            local: format!("{};tag={}", invite.header("To").unwrap(), self.user),
            remote: invite.header("From").unwrap().into(),
            target: invite.contact_uri().unwrap(),
            cseq: 100,
            audio: sdp::media_address(std::str::from_utf8(invite.body()).unwrap()).unwrap(),
            said,
            branch: String::new(),
        }
    }

    async fn hang_up(&self, line: &mut Line) {
        self.request(line, "BYE", None).await;
        self.expect_status(200).await;
    }

    async fn is_hung_up_on(&self) {
        let bye = self.expect("BYE").await;
        self.respond(&bye, 200, "").await;
    }

    async fn stays_quiet(&self) {
        let until = tokio::time::Instant::now() + Duration::from_millis(700);
        while let Some(m) = self.try_recv(until.duration_since(tokio::time::Instant::now())).await {
            // A carrier is asked now and then whether it is there.
            assert_eq!(m.method(), Some("OPTIONS"), "{} was sent {:?}", self.user, m.start_line());
        }
    }

    fn rtp_packet(seq: u16, pt: u8, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0x80, pt];
        p.extend(seq.to_be_bytes());
        p.extend((seq as u32 * 160).to_be_bytes());
        p.extend(7u32.to_be_bytes());
        p.extend(payload);
        p
    }

    async fn say(&self, line: &Line, byte: u8, packets: u16) {
        for seq in 0..packets {
            self.rtp.send_to(&Self::rtp_packet(seq + 1, 0, &[byte; 160]), line.audio).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn press(&self, line: &Line, key: u8) {
        static PRESSES: AtomicU32 = AtomicU32::new(1);
        let ts = PRESSES.fetch_add(1, Ordering::Relaxed) * 1000;
        for (seq, end) in [(900u16, 0u8), (901, 0x80), (902, 0x80)] {
            let mut p = Self::rtp_packet(seq, 101, &[key, end | 10, 1, 64]);
            p[4..8].copy_from_slice(&ts.to_be_bytes());
            self.rtp.send_to(&p, line.audio).await.unwrap();
        }
    }

    /// Whether audio like `want` arrives within a second.
    async fn hears(&self, want: impl Fn(&[u8]) -> bool) -> bool {
        let listen = async {
            let mut buf = [0u8; 2048];
            loop {
                let (n, _) = self.rtp.recv_from(&mut buf).await.unwrap();
                if n > 12 && want(&buf[12..n]) {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(1), listen).await.is_ok()
    }

    async fn drain_audio(&self) {
        let mut buf = [0u8; 2048];
        while self.rtp.try_recv_from(&mut buf).is_ok() {}
    }
}

async fn can_talk(a: &Phone, la: &Line, b: &Phone, lb: &Line) {
    a.drain_audio().await;
    b.drain_audio().await;
    tokio::join!(a.say(la, 0x11, 10), b.say(lb, 0x22, 10));
    assert!(b.hears(|p| p == [0x11; 160]).await, "{} hears {}", b.user, a.user);
    assert!(a.hears(|p| p == [0x22; 160]).await, "{} hears {}", a.user, b.user);
}

/// Two phones on a call with each other.
async fn on_a_call(a: &Phone, b: &Phone) -> (Line, Line) {
    let mut la = a.dial(&b.user).await;
    let invite = b.rings().await;
    a.expect_status(180).await;
    let lb = b.pick_up(&invite).await;
    a.connected(&mut la).await;
    (la, lb)
}

// --- between extensions ---------------------------------------------------------------------------

#[tokio::test]
async fn two_phones_talk_until_one_hangs_up() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    assert!(invite.header("From").unwrap().contains("200"), "shows who is calling");
    assert!(invite.header("From").unwrap().contains("Phone 200"));
    let via = invite.header("Via").unwrap();
    assert!(via.contains(&pbx.addr.to_string()), "replies must come back to the SIP port: {via}");
    a.expect_status(180).await;
    let lb = b.pick_up(&invite).await;
    a.connected(&mut la).await;
    pbx.call_becomes(CallState::Answered).await;
    can_talk(&a, &la, &b, &lb).await;
    assert!(pbx.server.on_a_call("200") && pbx.server.on_a_call("201"));

    a.hang_up(&mut la).await;
    b.is_hung_up_on().await;
    pbx.call_becomes(CallState::Ended).await;
    assert!(!pbx.server.on_a_call("200") && !pbx.server.on_a_call("201"));
    assert!(pbx.server.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_called_party_can_hang_up_first() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let (_, mut lb) = on_a_call(&a, &b).await;
    b.hang_up(&mut lb).await;
    a.is_hung_up_on().await;
    pbx.call_becomes(CallState::Ended).await;
}

#[tokio::test]
async fn giving_up_while_it_rings_stops_the_ringing() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    a.expect_status(180).await;
    a.request(&mut la, "CANCEL", None).await;
    a.refused(&mut la, 487).await;

    let cancel = b.expect("CANCEL").await;
    assert_eq!(cancel.via_branch(), invite.via_branch(), "a CANCEL must match its INVITE");
    b.respond(&cancel, 200, "").await;
    b.respond(&invite, 487, "").await;
    b.expect("ACK").await;
    let ended = pbx.call_becomes(CallState::Ended).await;
    assert!(ended.ended_at.is_some());
}

#[tokio::test]
async fn picking_up_as_the_caller_gives_up_hangs_up_cleanly() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    a.expect_status(180).await;
    a.request(&mut la, "CANCEL", None).await;
    b.expect("CANCEL").await;
    b.respond(&invite, 200, &b.sdp("")).await;
    b.expect("ACK").await;
    b.is_hung_up_on().await;
}

#[tokio::test]
async fn repeated_messages_do_not_make_a_second_call() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    a.send(&la.said.clone()).await; // the 100 was lost
    let invite = b.rings().await;
    a.send(&la.said.clone()).await;
    a.expect_status(180).await;
    let lb = b.pick_up(&invite).await;
    b.send(&lb.said).await; // the ACK was lost
    b.expect("ACK").await;

    // Our 200 is repeated until it is acknowledged.
    a.expect_status(200).await;
    a.connected(&mut la).await;
    a.stays_quiet().await;
    assert_eq!(pbx.calls().await.len(), 1);
}

#[tokio::test]
async fn hold_from_either_end_plays_music_and_resumes() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let (mut la, mut lb) = on_a_call(&a, &b).await;
    pbx.call_becomes(CallState::Answered).await;

    for (holder, line, other) in [(&a, &mut la, &b), (&b, &mut lb, &a)] {
        let hold = holder.sdp("a=sendonly\r\n");
        holder.request(line, "INVITE", Some(("application/sdp", &hold))).await;
        let ok = holder.expect_status(200).await;
        assert!(String::from_utf8_lossy(ok.body()).contains("a=recvonly"));
        holder.request(line, "ACK", None).await;
        pbx.call_becomes(CallState::Held).await;
        other.drain_audio().await;
        let is_music = |p: &[u8]| p.len() == 160 && p.iter().any(|b| *b != p[0]);
        assert!(other.hears(is_music).await, "{} hears music", other.user);

        let resume = holder.sdp("a=sendrecv\r\n");
        holder.request(line, "INVITE", Some(("application/sdp", &resume))).await;
        holder.expect_status(200).await;
        holder.request(line, "ACK", None).await;
        pbx.call_becomes(CallState::Answered).await;
    }
    can_talk(&a, &la, &b, &lb).await;
}

#[tokio::test]
async fn busy_and_unknown_numbers_are_refused() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    b.respond(&invite, 486, "").await;
    b.expect("ACK").await;
    a.refused(&mut la, 486).await;
    pbx.call_becomes(CallState::Busy).await;

    let mut la = a.dial("299").await;
    a.refused(&mut la, 404).await;
    a.stays_quiet().await;
}

#[tokio::test]
async fn a_stranger_cannot_end_somebody_elses_call() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let (la, _) = on_a_call(&a, &b).await;
    let mut forged = la.clone();
    forged.remote = "<sip:201@127.0.0.1>;tag=guess".into();
    a.request(&mut forged, "BYE", None).await;
    a.expect_status(481).await;
    b.stays_quiet().await;
}

// --- voicemail, groups, menus and queues ----------------------------------------------------------

#[tokio::test]
async fn an_unanswered_call_leaves_a_message_that_can_be_heard() {
    let pbx = Pbx::new(Options::default()).await;
    pbx.extension("201", "sip:201@pbx").await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    let cancel = b.expect("CANCEL").await; // gave up on them
    b.respond(&cancel, 200, "").await;
    b.respond(&invite, 487, "").await;
    a.connected(&mut la).await;
    tokio::time::sleep(Duration::from_millis(500)).await; // the tone
    a.say(&la, 0x33, 30).await;
    a.hang_up(&mut la).await;
    assert_eq!(pbx.call_becomes(CallState::Ended).await.answered_by, None, "nobody picked up");

    let lamp = b.expect("NOTIFY").await;
    assert!(String::from_utf8_lossy(lamp.body()).contains("Voice-Message: 1/0"));
    b.respond(&lamp, 200, "").await;

    let mut lb = b.dial("*97").await;
    b.connected(&mut lb).await;
    assert!(b.hears(|p| p.starts_with(&[0x33; 100])).await, "the message is played back");
    b.press(&lb, 7).await;
    let lamp = b.expect("NOTIFY").await;
    assert!(String::from_utf8_lossy(lamp.body()).contains("Voice-Message: 0/0"), "deleted");
    b.respond(&lamp, 200, "").await;
    b.is_hung_up_on().await;
}

#[tokio::test]
async fn declining_offers_the_caller_voicemail() {
    let pbx = Pbx::new(Options { on_decline: OnDecline::Announce, ..Default::default() }).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    b.respond(&invite, 603, "").await;
    b.expect("ACK").await;
    a.connected(&mut la).await;
    a.press(&la, 1).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    a.say(&la, 0x33, 20).await;
    a.hang_up(&mut la).await;
    b.expect("NOTIFY").await;
}

#[tokio::test]
async fn everybody_in_a_group_rings_and_the_first_wins() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    let phones = [pbx.phone("201").await, pbx.phone("202").await, pbx.phone("203").await];
    let mut group = RingGroup::create(pbx.tenant, RingStrategy::RingAll);
    group.members = phones.iter().map(|p| format!("sip:{}@pbx", p.user)).collect();
    pbx.extension("600", &format!("ringgroup:{}", group.base.id)).await;
    pbx.commit(Tx { ring_groups: vec![group], ..Default::default() }).await;
    let a = pbx.phone("200").await;
    let mut la = a.dial("600").await;
    let mut invites = Vec::new();
    for p in &phones {
        invites.push(p.rings().await);
    }
    assert_ne!(invites[0].call_id(), invites[1].call_id());
    let lit = |of: Lit| of.items.iter().map(|l| format!("{} {} {}", l.number, l.state, l.calls.len())).collect::<Vec<_>>();
    assert_eq!(lit(pbx.server.lit()), ["201 RINGING 1", "202 RINGING 1", "203 RINGING 1"]);
    let l1 = phones[1].pick_up(&invites[1]).await;
    a.connected(&mut la).await;
    phones[0].expect("CANCEL").await;
    phones[2].expect("CANCEL").await;
    can_talk(&a, &la, &phones[1], &l1).await;
    let now = pbx.server.lit();
    assert_eq!((now.talking[0].caller.as_str(), now.talking[0].callee.as_str()), ("200", "202"));
    assert_eq!(lit(now), ["200 BUSY 0", "202 BUSY 0"]);
    a.hang_up(&mut la).await;
    assert_eq!(pbx.call_becomes(CallState::Ended).await.answered_by.as_deref(), Some("202"));
    assert!(pbx.server.lit().talking.is_empty());
}

#[tokio::test]
async fn a_menu_choice_leads_to_a_phone() {
    let pbx = Pbx::new(Options::default()).await;
    let b = pbx.phone("201").await;
    let menu = pbx
        .server
        .svc
        .ivrs
        .create(pbx.tenant, serde_json::json!({"1": "sip:201@pbx"}), None, Some(3000), None, None)
        .await
        .unwrap();
    pbx.did("+14155550100", &format!("ivr:{}", menu.base.id)).await;
    let caller = Phone::new("+14155559999", pbx.addr).await;
    let mut lc = caller.dial("+14155550100").await;
    caller.connected(&mut lc).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    caller.press(&lc, 1).await;
    let invite = b.rings().await;
    assert!(caller.hears(|p| p.iter().any(|b| *b != 0xff)).await, "hears it ringing");
    let lb = b.pick_up(&invite).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    can_talk(&caller, &lc, &b, &lb).await;
    caller.hang_up(&mut lc).await;
    b.is_hung_up_on().await;
}

#[tokio::test]
async fn a_queue_plays_music_until_a_member_answers() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    let mut queue = commos_core::entities::queue::Queue::create(
        pbx.tenant,
        commos_core::entities::queue::QueueStrategy::Ringall,
    );
    queue.members = vec!["sip:201@pbx".into()];
    pbx.extension("700", &format!("queue:{}", queue.base.id)).await;
    pbx.commit(Tx { queues: vec![queue], ..Default::default() }).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("700").await;
    a.connected(&mut la).await;
    let invite = b.rings().await;
    a.drain_audio().await;
    assert!(a.hears(|p| p.iter().any(|b| *b != p[0])).await, "music");
    let lb = b.pick_up(&invite).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    can_talk(&a, &la, &b, &lb).await;
}

/// A queue at 700 that these phones answer.
async fn queue_at_700(pbx: &Pbx, members: &[&str], callback: Option<Uuid>) {
    let mut queue = commos_core::entities::queue::Queue::create(
        pbx.tenant,
        commos_core::entities::queue::QueueStrategy::Ringall,
    );
    queue.members = members.iter().map(|m| format!("sip:{m}@pbx")).collect();
    queue.callback_object_id = callback;
    pbx.extension("700", &format!("queue:{}", queue.base.id)).await;
    pbx.commit(Tx { queues: vec![queue], ..Default::default() }).await;
}

#[tokio::test]
async fn a_queue_serves_whoever_came_first() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE * 3, ..Default::default() }).await;
    queue_at_700(&pbx, &["201"], None).await;
    let (a, b, late) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let mut la = a.dial("700").await;
    a.connected(&mut la).await;
    let invite = b.rings().await;
    let mut ll = late.dial("700").await;
    late.connected(&mut ll).await;
    b.stays_quiet().await;
    let mut lb = b.pick_up(&invite).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    b.hang_up(&mut lb).await;
    a.is_hung_up_on().await;
    let next = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(m) = b.try_recv(PATIENCE).await.filter(|m| m.method() == Some("INVITE")) {
                break m;
            }
        }
    });
    assert!(next.await.expect("their turn").header("From").unwrap().contains("202"));
}

#[tokio::test]
async fn a_caller_can_be_called_back_instead_of_waiting() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE, ..Default::default() }).await;
    let offer = pbx.server.svc.objects.put(pbx.tenant, commos_core::entities::object::ObjectKind::Other, None, &[0x44; 1600]).await.unwrap();
    queue_at_700(&pbx, &["201"], Some(offer.base.id)).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("203").await);
    // Whoever could answer is on the phone.
    let (mut lb, _lc) = on_a_call(&b, &c).await;
    let mut la = a.dial("700").await;
    a.connected(&mut la).await;
    assert!(a.hears(|p| p == [0x44; 160]).await, "the offer");
    a.press(&la, 1).await;
    a.is_hung_up_on().await;
    b.stays_quiet().await;
    b.hang_up(&mut lb).await;
    c.is_hung_up_on().await;
    let invite = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(m) = b.try_recv(PATIENCE).await.filter(|m| m.method() == Some("INVITE")) {
                break m;
            }
        }
    });
    let invite = invite.await.expect("rings whoever answers first");
    let lb = b.pick_up(&invite).await;
    let la = a.pick_up(&a.rings().await).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    can_talk(&a, &la, &b, &lb).await;
}

#[tokio::test]
async fn somebody_who_cannot_be_called_back_does_not_hold_up_the_queue() {
    let pbx = Pbx::new(Options { no_answer: PATIENCE, ..Default::default() }).await;
    let offer = pbx.server.svc.objects.put(pbx.tenant, commos_core::entities::object::ObjectKind::Other, None, &[0x44; 1600]).await.unwrap();
    queue_at_700(&pbx, &["201"], Some(offer.base.id)).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("203").await);
    let (mut lb, _lc) = on_a_call(&b, &c).await;
    let mut la = a.dial("700").await;
    a.connected(&mut la).await;
    assert!(a.hears(|p| p == [0x44; 160]).await, "the offer");
    a.press(&la, 1).await;
    a.is_hung_up_on().await;
    b.hang_up(&mut lb).await;
    c.is_hung_up_on().await;
    let rings_b = || async {
        // Long enough for a caller to hear the offer and look again, and far less than the minute before the
        // next try.
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                if let Some(m) = b.try_recv(PATIENCE).await.filter(|m| m.method() == Some("INVITE")) {
                    break m;
                }
            }
        })
        .await
    };
    b.pick_up(&rings_b().await.expect("rings whoever answers first")).await;
    a.respond(&a.rings().await, 486, "").await;
    b.is_hung_up_on().await;

    let mut lc = c.dial("700").await;
    c.connected(&mut lc).await;
    b.pick_up(&rings_b().await.expect("the next caller is not kept waiting")).await;
}

// --- outside calls --------------------------------------------------------------------------------

#[tokio::test]
async fn outside_calls_log_in_to_the_trunk_and_show_our_number() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
    pbx.trunk(&carrier, true).await;
    pbx.did("+14155550100", "sip:200@pbx").await;
    let mut la = a.dial("4155551234").await; // ten digits, as people dial

    let first = carrier.expect("INVITE").await;
    assert_eq!(first.request_uri().unwrap().split('@').next(), Some("sip:+14155551234"));
    assert!(first.header("From").unwrap().contains("+14155550100"));
    let challenge = format!(
        "SIP/2.0 407 X\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=c\r\nCall-ID: {}\r\nCSeq: {}\r\n\
         Proxy-Authenticate: Digest realm=\"c\", nonce=\"n\"\r\nContent-Length: 0\r\n\r\n",
        first.header("Via").unwrap(),
        first.header("From").unwrap(),
        first.header("To").unwrap(),
        first.call_id().unwrap(),
        first.header("CSeq").unwrap()
    );
    carrier.send(&challenge).await;
    carrier.expect("ACK").await;
    let second = carrier.rings().await;
    assert!(second.header("Proxy-Authorization").unwrap().contains("username=\"acct\""));
    assert!(second.cseq_parts().unwrap().0 > first.cseq_parts().unwrap().0);
    let lc = carrier.pick_up(&second).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &carrier, &lc).await;
    a.hang_up(&mut la).await;
    carrier.is_hung_up_on().await;
}

#[tokio::test]
async fn emergency_calls_always_go_out() {
    // Denied international, a carrier that is down, and an extension with the same number: none
    // of it may stand in the way.
    for (dialled, sent) in [("911", "911"), ("9911", "911"), ("777", "777")] {
        let pbx = Pbx::new(Options::default()).await;
        pbx.extension("911", "sip:911@pbx").await;
        let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
        pbx.trunk(&carrier, false).await;
        let mut gw = pbx.store.list_gateways(pbx.tenant, 1, None).await.unwrap().items.remove(0);
        gw.base.version += 1;
        gw.health = commos_core::entities::gateway::GatewayHealth::Offline;
        pbx.commit(Tx { gateways: vec![gw], ..Default::default() }).await;
        a.dial(dialled).await;
        let invite = carrier.expect("INVITE").await;
        assert!(invite.request_uri().unwrap().starts_with(&format!("sip:{sent}@")), "{dialled}");
    }
}

#[tokio::test]
async fn policy_applies_to_dialled_and_forwarded_calls() {
    let pbx = Pbx::new(Options { voicemail: false, ..Default::default() }).await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
    pbx.trunk(&carrier, false).await;
    let mut la = a.dial("011442079460000").await;
    a.refused(&mut la, 403).await;
    pbx.call_becomes(CallState::Rejected).await;

    let mut rule = Forwarding::create(pbx.tenant, "201", ForwardMode::Always);
    rule.targets = vec!["external:+442079460000".into()];
    pbx.extension("201", "sip:201@pbx").await;
    pbx.commit(Tx { forwardings: vec![rule], ..Default::default() }).await;
    let mut la = a.dial("201").await;
    a.refused(&mut la, 480).await;
    carrier.stays_quiet().await;
}

#[tokio::test]
async fn a_trunk_that_is_down_is_skipped_and_none_at_all_is_an_error() {
    let pbx = Pbx::new(Options::default()).await;
    let a = pbx.phone("200").await;
    let mut la = a.dial("+14155551234").await;
    a.refused(&mut la, 503).await; // not an echo of their own voice
    pbx.call_becomes(CallState::Failed).await;

    let (bad, good) = (Phone::new("bad", pbx.addr).await, Phone::new("good", pbx.addr).await);
    pbx.trunk(&bad, false).await;
    tokio::time::sleep(Duration::from_millis(2)).await;
    pbx.trunk(&good, false).await;
    let mut la = a.dial("+14155551234").await;
    let first = tokio::select! {
        i = bad.expect("INVITE") => (&bad, &good, i),
        i = good.expect("INVITE") => (&good, &bad, i),
    };
    first.0.respond(&first.2, 503, "").await;
    let invite = first.1.rings().await;
    first.1.pick_up(&invite).await;
    a.connected(&mut la).await;
}

#[tokio::test]
async fn the_callers_hear_what_a_carrier_says_before_answering() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
    pbx.trunk(&carrier, false).await;
    let mut la = a.dial("+14155551234").await;
    let invite = carrier.expect("INVITE").await;
    carrier.respond(&invite, 183, &carrier.sdp("")).await;
    let to_us = sdp::media_address(std::str::from_utf8(invite.body()).unwrap()).unwrap();
    for seq in 0..10 {
        carrier.rtp.send_to(&Phone::rtp_packet(seq + 1, 0, &[0x33; 160]), to_us).await.unwrap();
    }
    let progress = a.expect_status(183).await;
    assert!(sdp::media_address(std::str::from_utf8(progress.body()).unwrap()).is_some());
    assert!(a.hears(|p| p == [0x33; 160]).await, "the announcement");
    let lc = carrier.pick_up(&invite).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &carrier, &lc).await;
}

/// Answer a request with a digest challenge.
async fn challenge(p: &Phone, req: &SipMessage) {
    let mut r = "SIP/2.0 401 X\r\nWWW-Authenticate: Digest realm=\"c\", nonce=\"n\"\r\n".to_string();
    for h in ["Via", "From", "To", "Call-ID", "CSeq"] {
        r += &format!("{h}: {}\r\n", req.header(h).unwrap());
    }
    p.send(&(r + "Content-Length: 0\r\n\r\n")).await;
}

#[tokio::test]
async fn we_log_in_to_a_carrier_and_take_its_calls() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
    pbx.trunk(&carrier, true).await;
    pbx.did("+14155550100", "sip:200@pbx").await;

    let first = carrier.expect("REGISTER").await;
    challenge(&carrier, &first).await;
    let second = carrier.expect("REGISTER").await;
    assert!(second.header("Authorization").unwrap().contains("username=\"acct\""));
    assert_eq!(second.call_id(), first.call_id());
    let contact = second.contact_uri().unwrap();
    carrier.respond(&second, 200, "").await;

    // The call comes from another of their machines, to the address we registered; our number is
    // only in To.
    let elsewhere = Phone::new("4155559999", pbx.addr).await;
    let mut call = Line {
        call_id: message::rand_tag(),
        local: "<sip:4155559999@carrier>;tag=x".into(),
        remote: "<sip:4155550100@carrier>".into(),
        target: contact,
        cseq: 0,
        audio: pbx.addr,
        said: String::new(),
        branch: String::new(),
    };
    elsewhere.request(&mut call, "INVITE", Some(("application/sdp", &elsewhere.sdp("")))).await;
    let invite = a.rings().await;
    assert!(invite.header("From").unwrap().contains("4155559999"));
    let la = a.pick_up(&invite).await;
    elsewhere.connected(&mut call).await;
    can_talk(&a, &la, &elsewhere, &call).await;
    assert_eq!(pbx.call_becomes(CallState::Answered).await.direction, Direction::Inbound);
}

#[tokio::test]
async fn a_carrier_cannot_call_out_through_us() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("200", pbx.addr).await);
    pbx.trunk(&carrier, false).await;
    pbx.did("+14155550100", "sip:200@pbx").await;
    let ping = carrier.expect("OPTIONS").await;
    carrier.respond(&ping, 200, "").await;
    for number in ["+14155551234", "200", "*98"] {
        let mut l = carrier.dial(number).await;
        carrier.refused(&mut l, 404).await;
    }
    // Nor, once connected, have us transfer it somewhere.
    let mut l = carrier.dial("+14155550100").await;
    let invite = a.rings().await;
    a.pick_up(&invite).await;
    carrier.connected(&mut l).await;
    refer(&carrier, &mut l, "+14155551234").await;
    carrier.expect_status(603).await;
}

#[tokio::test]
async fn a_carrier_that_stops_answering_is_noticed_and_comes_back() {
    let pbx = Pbx::new(Options::default()).await;
    let carrier = Phone::new("carrier", pbx.addr).await;
    pbx.trunk(&carrier, true).await;
    let gw = pbx.store.list_gateways(pbx.tenant, 1, None).await.unwrap().items.remove(0);
    let trunking = &pbx.server.svc.trunking;
    let r = carrier.expect("REGISTER").await;
    carrier.respond(&r, 403, "").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s = trunking.status.get(gw.base.id).unwrap();
    assert!(s.answering && s.login == crate::control::trunking::Login::Refused(403));
}

#[tokio::test]
async fn a_carrier_known_by_name_is_found_and_so_is_its_second_machine() {
    let pbx = Pbx::new(Options::default()).await;
    let (dead, alive) = (UdpSocket::bind("127.0.0.1:0").await.unwrap(), Phone::new("carrier", pbx.addr).await);
    let port = |s: &UdpSocket| s.local_addr().unwrap().port();
    let records = vec![(1, port(&dead), "127.0.0.1"), (2, port(&alive.sip), "127.0.0.1")];
    *pbx.server.srv.ask.lock().unwrap() = vec![crate::sip::srv::tests::name_server(records).await];
    let name = "sip.carrier.example";
    assert_eq!(pbx.server.flow_to(name).await.unwrap().peer(), dead.local_addr().unwrap());
    pbx.server.try_another_machine(name);
    pbx.trunk_at(name.into(), false).await;
    let a = pbx.phone("200").await;
    let mut la = a.dial("+14155550123").await;
    let invite = alive.rings().await;
    assert!(invite.request_uri().unwrap().starts_with("sip:+14155550123@sip.carrier.example"));
    let lc = alive.pick_up(&invite).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &alive, &lc).await;
    // An address that says exactly where it is needs no asking.
    assert!(pbx.server.machines_of("127.0.0.1").await.is_empty());
    assert!(pbx.server.machines_of("sip.carrier.example:5060").await.is_empty());
}

#[tokio::test]
async fn somebody_can_be_added_to_a_call_and_anybody_can_leave_it() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (mut la, lb) = on_a_call(&a, &b).await;
    let routing = &pbx.server.svc.routing;
    let id = pbx.call_becomes(CallState::Answered).await.base.id;
    routing.add(pbx.tenant, id, "sip:202@pbx".into()).await.unwrap();
    let invite = c.rings().await;
    // Until they answer, the two go on talking.
    b.say(&lb, 0xff, 3).await;
    a.say(&la, 0x21, 10).await;
    assert!(b.hears(|p| p == [0x21; 160]).await);
    let mut lc = c.pick_up(&invite).await;
    while pbx.server.lit().talking.first().is_none_or(|t| t.others != ["202"]) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    c.say(&lc, 0xff, 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await; // the tone as they came in
    b.drain_audio().await;
    c.drain_audio().await;
    a.say(&la, 0x11, 10).await;
    assert!(b.hears(|p| p == [0x11; 160]).await && c.hears(|p| p == [0x11; 160]).await);

    // Whoever began the call leaves, and the others go on.
    a.hang_up(&mut la).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!pbx.server.on_a_call("200"));
    c.drain_audio().await;
    b.say(&lb, 0x12, 10).await;
    assert!(c.hears(|p| p == [0x12; 160]).await);
    let now = pbx.server.lit().talking;
    assert_eq!((now[0].caller.as_str(), now[0].callee.as_str(), now[0].others.len()), ("201", "202", 0));

    c.hang_up(&mut lc).await;
    b.is_hung_up_on().await;
    let call = pbx.call_becomes(CallState::Ended).await;
    assert_eq!(call.answered_by.as_deref(), Some("201"));
    assert!(routing.add(pbx.tenant, id, "sip:202@pbx".into()).await.is_err(), "it is over");
}

#[tokio::test]
async fn adding_somebody_who_declines_changes_nothing() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (la, mut lb) = on_a_call(&a, &b).await;
    let id = pbx.call_becomes(CallState::Answered).await.base.id;
    pbx.server.svc.routing.add(pbx.tenant, id, "sip:202@pbx".into()).await.unwrap();
    let invite = c.rings().await;
    c.respond(&invite, 486, "").await;
    c.expect("ACK").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    b.say(&lb, 0xff, 3).await;
    b.drain_audio().await;
    a.say(&la, 0x31, 10).await;
    assert!(b.hears(|p| p == [0x31; 160]).await);
    b.hang_up(&mut lb).await;
    a.is_hung_up_on().await;
}

// --- transfer ------------------------------------------------------------------------------------

async fn refer(p: &Phone, line: &mut Line, to: &str) {
    line.cseq += 1;
    p.send(&message::request(
        "REFER",
        &line.target,
        &[
            ("Via", message::via("UDP", p.sip.local_addr().unwrap(), &message::branch())),
            ("From", line.local.clone()),
            ("To", line.remote.clone()),
            ("Call-ID", line.call_id.clone()),
            ("CSeq", format!("{} REFER", line.cseq)),
            ("Refer-To", format!("<sip:{to}>")),
        ],
        None,
    ))
    .await;
}

/// The one who transferred is told it worked, then hung up on.
async fn is_released(p: &Phone) {
    p.expect_status(202).await;
    let n = p.expect("NOTIFY").await;
    assert!(String::from_utf8_lossy(n.body()).contains("200 OK"));
    p.respond(&n, 200, "").await;
    p.is_hung_up_on().await;
}

#[tokio::test]
async fn either_party_can_hand_the_other_to_a_third() {
    for caller_transfers in [true, false] {
        let pbx = Pbx::new(Options::default()).await;
        let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
        let (mut la, mut lb) = on_a_call(&a, &b).await;
        let (gone, stays, l, ls) = match caller_transfers {
            true => (&a, &b, &mut la, &lb),
            false => (&b, &a, &mut lb, &la),
        };
        refer(gone, l, "202@pbx").await;
        is_released(gone).await;
        let invite = c.rings().await;
        assert!(invite.header("From").unwrap().contains(&format!("sip:{}@", stays.user)), "who it is now from");
        let lc = c.pick_up(&invite).await;
        can_talk(stays, ls, &c, &lc).await;
        assert_eq!(pbx.calls().await.len(), 1);
    }
}

#[tokio::test]
async fn asking_first_then_joining_the_two() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (mut la, lb) = on_a_call(&a, &b).await;
    let (l2, lc) = on_a_call(&a, &c).await;
    // Nobody may join a call they are not in.
    let stranger = Phone::new("201", pbx.addr).await;
    let mut forged = la.clone();
    forged.local = "<sip:200@pbx>;tag=wrong".into();
    refer(&stranger, &mut forged, "202@pbx").await;
    stranger.expect_status(481).await;

    refer(&a, &mut la, &format!("202@pbx?Replaces={}%3Bto-tag%3Dx%3Bfrom-tag%3Dy", l2.call_id)).await;
    // Both of its calls end.
    let (mut byes, mut notified) = (0, false);
    while byes < 2 || !notified {
        let m = a.recv().await;
        match m.method() {
            Some("BYE") => byes += 1,
            Some("NOTIFY") => notified = true,
            _ => continue,
        }
        a.respond(&m, 200, "").await;
    }
    can_talk(&b, &lb, &c, &lc).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let states: Vec<_> = pbx.calls().await.iter().map(|c| c.state).collect();
    assert_eq!(states, [CallState::Ended, CallState::Answered]);
}

// --- opening hours, feature codes, calling rules ---------------------------------------------------

#[tokio::test]
async fn opening_hours_decide_where_a_call_goes() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let flows = crate::control::callflow::CallFlowService::new(pbx.store.clone(), crate::relay::RelaySignal::new());
    let graph = |forced: &str| {
        serde_json::json!({
            "nodes": [
                {"id": "hours", "type": "HOURS", "override": forced},
                {"id": "day", "type": "GOTO", "destination_ref": "sip:201"},
                {"id": "night", "type": "GOTO", "destination_ref": "sip:202"},
            ],
            "edges": [{"from": "hours", "to": "day", "on": "open"}, {"from": "hours", "to": "night", "on": "closed"}]
        })
    };
    let flow = flows.create(pbx.tenant, "Office", Some(graph("OPEN"))).await.unwrap().base.id;
    flows.publish(pbx.tenant, flow).await.unwrap();
    pbx.extension("100", &format!("callflow:{flow}")).await;
    let mut la = a.dial("100").await;
    b.rings().await;
    a.request(&mut la, "CANCEL", None).await;

    // A draft changes nothing until it is published.
    flows.edit(pbx.tenant, flow, None, Some(graph("CLOSED"))).await.unwrap();
    pbx.server.svc.table.invalidate();
    let b2 = pbx.phone("201").await;
    let mut la = a.dial("100").await;
    b2.rings().await;
    a.request(&mut la, "CANCEL", None).await;
    flows.publish(pbx.tenant, flow).await.unwrap();
    pbx.server.svc.table.invalidate();
    a.dial("100").await;
    c.rings().await;
}

/// Dial a code and listen until we are hung up on.
async fn code(p: &Phone, code: &str) {
    let mut l = p.dial(code).await;
    p.connected(&mut l).await;
    p.is_hung_up_on().await;
}

#[tokio::test]
async fn a_phone_can_forward_itself_and_ask_for_quiet() {
    let pbx = Pbx::new(Options { voicemail: false, ..Default::default() }).await;
    for n in ["200", "201", "202"] {
        pbx.extension(n, &format!("sip:{n}@pbx")).await;
    }
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    code(&b, "*72202").await;
    let mut la = a.dial("201").await;
    c.rings().await;
    a.request(&mut la, "CANCEL", None).await;
    a.expect_status(487).await;

    let a = pbx.phone("200").await;
    code(&b, "*73").await;
    code(&b, "*78").await;
    let mut la = a.dial("201").await;
    a.refused(&mut la, 480).await;
    b.stays_quiet().await;
    code(&b, "*79").await;
    a.dial("201").await;
    b.rings().await;

    // Who called last?
    let b = pbx.phone("201").await;
    let a2 = pbx.phone("200").await;
    b.dial("*69").await;
    a2.rings().await;
}

#[tokio::test]
async fn calling_rules_apply_however_a_call_is_made() {
    use commos_core::common::EntityBase;
    use commos_core::entities::document::{Policy, PolicyEffect};
    let pbx = Pbx::new(Options { voicemail: false, international: false, ..Default::default() }).await;
    for n in ["101", "102", "200"] {
        pbx.extension(n, &format!("sip:{n}@pbx")).await;
    }
    let (room, other, desk) = (pbx.phone("101").await, pbx.phone("102").await, pbx.phone("200").await);
    let carrier = Phone::new("carrier", pbx.addr).await;
    pbx.trunk(&carrier, false).await;
    pbx.did("+14155550100", "sip:200@pbx").await;
    let rule = |subject: &str, effect, conditions: serde_json::Value| {
        let base = EntityBase::new(pbx.tenant);
        let p = Policy { base, subject: subject.into(), effect, conditions: conditions.as_object().cloned(), priority: None };
        crate::store::Doc::of(&p).unwrap()
    };
    pbx.commit(Tx {
        documents: vec![
            rule("extension:1*", PolicyEffect::Deny, serde_json::json!({"destinations": ["NATIONAL", "INTERNATIONAL"]})),
            rule("extension:1*", PolicyEffect::Deny, serde_json::json!({"numbers": ["1*"]})),
            rule("extension:200", PolicyEffect::Allow, serde_json::json!({"destinations": ["INTERNATIONAL"]})),
            rule("caller:+14155559999", PolicyEffect::Deny, serde_json::json!(null)),
        ],
        ..Default::default()
    })
    .await;
    for n in ["4155551234", "102"] {
        let mut l = room.dial(n).await;
        room.refused(&mut l, 403).await;
    }
    other.stays_quiet().await;
    // Forwarding to outside is no way round it.
    let mut l = room.dial("*724155551234").await;
    room.connected(&mut l).await;
    room.is_hung_up_on().await;
    assert!(pbx.store.list_forwardings(pbx.tenant, 1, None).await.unwrap().items.is_empty());
    room.dial("911").await;
    assert!(carrier.expect("INVITE").await.request_uri().unwrap().starts_with("sip:911@"));

    let mut l = room.dial("200").await;
    desk.rings().await;
    room.request(&mut l, "CANCEL", None).await;
    let desk = pbx.phone("200").await;
    desk.dial("011442079460000").await;
    loop {
        if carrier.expect("INVITE").await.request_uri().unwrap().starts_with("sip:+442079460000@") {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut pest = Phone::new("+14155559999", pbx.addr).await;
    std::mem::swap(&mut pest.sip, &mut { carrier }.sip);
    let mut l = pest.dial("+14155550100").await;
    pest.refused(&mut l, 403).await;
}

// --- lamps, parking, pickup, intercom --------------------------------------------------------------

/// Subscribe to `event` for `number`, and see what the phone is told first.
async fn watch(p: &Phone, number: &str, event: &str) -> (Line, String) {
    let mut l = Line {
        call_id: message::rand_tag(),
        local: format!("<sip:{}@127.0.0.1>;tag={}", p.user, message::rand_tag()),
        remote: format!("<sip:{number}@127.0.0.1>"),
        target: format!("sip:{number}@{}", p.server),
        cseq: 0,
        audio: p.server,
        said: String::new(),
        branch: String::new(),
    };
    subscribe(p, &mut l, event, 600).await;
    let ok = p.expect_status(200).await;
    l.remote = ok.header("To").unwrap().into();
    (l, told(p).await)
}

async fn subscribe(p: &Phone, l: &mut Line, event: &str, expires: u32) {
    l.cseq += 1;
    let headers = [
        ("Via", message::via("UDP", p.sip.local_addr().unwrap(), &message::branch())),
        ("From", l.local.clone()),
        ("To", l.remote.clone()),
        ("Call-ID", l.call_id.clone()),
        ("CSeq", format!("{} SUBSCRIBE", l.cseq)),
        ("Contact", p.contact()),
        ("Event", event.to_string()),
        ("Expires", expires.to_string()),
    ];
    p.send(&message::request("SUBSCRIBE", &l.target, &headers, None)).await;
}

async fn told(p: &Phone) -> String {
    let n = p.expect("NOTIFY").await;
    p.respond(&n, 200, "").await;
    format!("{} {}", n.header("Subscription-State").unwrap(), String::from_utf8_lossy(n.body()))
}

#[tokio::test]
async fn a_lamp_follows_what_an_extension_is_doing() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, desk) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (mut sub, first) = watch(&desk, "201", "dialog").await;
    assert!(first.contains("version=\"0\"") && first.contains("<state>terminated</state>"), "{first}");
    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    assert!(told(&desk).await.contains("<state>early</state>"));
    b.pick_up(&invite).await;
    a.connected(&mut la).await;
    // Ringing ends as the call begins; what counts is where it settles.
    let mut last = told(&desk).await;
    while !last.contains("confirmed") {
        last = told(&desk).await;
    }
    a.hang_up(&mut la).await;
    assert!(told(&desk).await.contains("terminated</state>"));

    subscribe(&desk, &mut sub, "dialog", 0).await;
    assert!(told(&desk).await.starts_with("terminated;"));
    a.dial("201").await;
    b.rings().await;
    desk.stays_quiet().await;

    subscribe(&desk, &mut Line { call_id: "x".into(), ..sub }, "presence", 60).await;
    desk.expect_status(489).await;
}

#[tokio::test]
async fn a_subscribed_phone_hears_of_messages_however_they_go() {
    let pbx = Pbx::new(Options::default()).await;
    let a = pbx.phone("200").await;
    let (_, first) = watch(&a, "200", "message-summary").await;
    assert!(first.contains("Voice-Message: 0/0"), "{first}");
    let vms = pbx.server.svc.voicemails.clone();
    let vm = vms.save(pbx.tenant, Uuid::now_v7(), Some("200".into()), &[0xff; 800]).await.unwrap();
    assert!(told(&a).await.contains("Voice-Message: 1/0"));
    vms.delete(pbx.tenant, vm.base.id).await.unwrap();
    loop {
        if told(&a).await.contains("Voice-Message: 0/0") {
            break;
        }
    }
}

#[tokio::test]
async fn a_ringing_call_can_be_answered_at_another_phone() {
    let pbx = Pbx::new(Options { no_answer: Duration::from_secs(5), ..Default::default() }).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let mut lc = c.dial("*8").await;
    c.refused(&mut lc, 404).await;
    let mut la = a.dial("201").await;
    b.rings().await;
    let mut lc = c.dial("*8").await;
    c.refused(&mut lc, 404).await; // not in a group with them
    let mut lc = c.dial("**201").await;
    c.connected(&mut lc).await;
    a.connected(&mut la).await;
    b.expect("CANCEL").await;
    can_talk(&a, &la, &c, &lc).await;
    a.hang_up(&mut la).await;
    c.is_hung_up_on().await;

    let mut team = RingGroup::create(pbx.tenant, RingStrategy::Sequential);
    team.members = vec!["sip:201".into(), "sip:202".into()];
    pbx.commit(Tx { ring_groups: vec![team], ..Default::default() }).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let mut la = a.dial("201").await;
    b.rings().await;
    let mut lc = c.dial("*8").await;
    c.connected(&mut lc).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &c, &lc).await;
}

#[tokio::test]
async fn a_call_can_be_parked_and_taken_at_another_phone() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (_, idle) = watch(&c, "*701", "dialog").await;
    assert!(idle.contains("terminated</state>"));
    let mut lc = c.dial("*701").await;
    c.refused(&mut lc, 404).await;

    // B parks A in place 1.
    let (la, mut lb) = on_a_call(&a, &b).await;
    refer(&b, &mut lb, "*701@pbx").await;
    is_released(&b).await;
    assert!(told(&c).await.contains("confirmed"));
    assert!(a.hears(|p| p.iter().any(|b| *b != 0xff)).await, "music");
    let parked = pbx.server.svc.routing.parking.all();
    assert_eq!((parked[0].caller.as_str(), parked[0].parked_by.as_deref()), ("200", Some("201")));
    let mut lc = c.dial("*701").await;
    c.connected(&mut lc).await;
    can_talk(&a, &la, &c, &lc).await;
    assert!(pbx.server.svc.routing.parking.all().is_empty());
}

#[tokio::test]
async fn a_call_parked_from_the_dashboard_goes_back_if_nobody_takes_it() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let (la, _) = on_a_call(&a, &b).await;
    let id = *pbx.server.calls.lock().unwrap().keys().next().unwrap();
    pbx.server.tell(id, Event::Transfer { to: Dest::parse("park"), by: Some("201".into()) });
    b.is_hung_up_on().await;
    assert_eq!(pbx.server.svc.routing.parking.at(1).unwrap().parked_by.as_deref(), Some("201"));
    let invite = b.rings().await;
    let lb = b.pick_up(&invite).await;
    can_talk(&a, &la, &b, &lb).await;
}

#[tokio::test]
async fn parking_with_an_attended_transfer() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let (la, mut lb) = on_a_call(&a, &b).await;
    let mut hearing = b.dial("*70").await;
    b.connected(&mut hearing).await; // is told "one"
    let replaces = hearing.call_id.clone();
    refer(&b, &mut lb, &format!("*70@pbx?Replaces={replaces}")).await;
    is_released(&b).await;
    for _ in 0..50 {
        if pbx.server.svc.routing.parking.at(1).is_some_and(|p| p.caller == "200") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut lc = c.dial("*701").await;
    c.connected(&mut lc).await;
    can_talk(&a, &la, &c, &lc).await;
}

#[tokio::test]
async fn an_intercom_call_asks_the_phone_to_answer_itself() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut la = a.dial("*80201").await;
    let invite = b.rings().await;
    assert!(invite.header("Call-Info").unwrap().contains("answer-after=0"));
    let lb = b.pick_up(&invite).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &b, &lb).await;
    let c = pbx.phone("202").await;
    let mut lc = c.dial("*80201").await;
    c.refused(&mut lc, 486).await;
}

// --- conferences ----------------------------------------------------------------------------------

async fn conference(pbx: &Pbx, number: &str, pin: Option<&str>) -> Uuid {
    let c = Conference {
        base: EntityBase::new(pbx.tenant),
        name: None,
        state: ConferenceState::Active,
        participants: vec![],
        pin: pin.map(Into::into),
    };
    pbx.commit(Tx { documents: vec![Doc::of(&c).unwrap()], ..Default::default() }).await;
    pbx.extension(number, &format!("conference:{}", c.base.id)).await;
    c.base.id
}

#[tokio::test]
async fn a_conference_brings_everybody_together() {
    let pbx = Pbx::new(Options::default()).await;
    let id = conference(&pbx, "600", None).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let mut lines = Vec::new();
    for p in [&a, &b, &c] {
        let mut l = p.dial("600").await;
        p.connected(&mut l).await;
        lines.push(l);
    }
    let rooms = pbx.server.svc.routing.rooms.clone();
    while rooms.present(id).len() < 3 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Phones are only sent audio once they have sent some.
    for (p, l) in [&a, &b, &c].into_iter().zip(&lines) {
        p.say(l, 0xff, 3).await;
    }
    tokio::time::sleep(Duration::from_millis(600)).await; // the tones as people came in
    for p in [&a, &b, &c] {
        p.drain_audio().await;
    }
    a.say(&lines[0], 0x11, 10).await;
    let heard = |p: &[u8]| p == [0x11; 160];
    assert!(b.hears(heard).await && c.hears(heard).await);
    assert!(!a.hears(heard).await, "not themselves");

    // Muted, nobody hears them.
    let call = rooms.present(id).iter().find(|p| p.guest.number == "200").unwrap().guest.call_id;
    assert!(rooms.mute(id, call, true));
    b.drain_audio().await;
    a.say(&lines[0], 0x12, 10).await;
    assert!(!b.hears(|p| p == [0x12; 160]).await);

    a.hang_up(&mut lines[0]).await;
    pbx.server.svc.routing.rooms.close(id);
    b.is_hung_up_on().await;
    c.is_hung_up_on().await;
    while !rooms.present(id).is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn outsiders_need_the_pin_unless_invited() {
    let pbx = Pbx::new(Options::default()).await;
    let id = conference(&pbx, "600", Some("1224")).await;
    let carrier = Phone::new("+14155550199", pbx.addr).await;
    pbx.trunk(&carrier, false).await;
    pbx.did("+14155550100", &format!("conference:{id}")).await;
    let rooms = pbx.server.svc.routing.rooms.clone();
    let mut l = carrier.dial("+14155550100").await;
    carrier.connected(&mut l).await;
    for k in [1, 2, 2] {
        carrier.press(&l, k).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(rooms.present(id).is_empty());
    carrier.press(&l, 4).await;
    carrier.press(&l, 11).await; // #
    let arrives = async {
        while rooms.present(id).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(6), arrives).await.expect("let in");
    carrier.hang_up(&mut l).await;
}

#[tokio::test]
async fn one_phone_speaks_through_all_of_a_groups() {
    let pbx = Pbx::new(Options::default()).await;
    let mut team = RingGroup::create(pbx.tenant, RingStrategy::RingAll);
    team.members = ["sip:200", "sip:201", "sip:202"].map(String::from).to_vec();
    let to = format!("ringgroup:{}", team.base.id);
    pbx.commit(Tx { ring_groups: vec![team], ..Default::default() }).await;
    pbx.extension("300", &to).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let mut la = a.dial("*81300").await;
    a.connected(&mut la).await;
    let mut lines = Vec::new();
    for p in [&b, &c] {
        let invite = p.rings().await;
        assert!(invite.header("Call-Info").unwrap().contains("answer-after=0"));
        let l = p.pick_up(&invite).await;
        p.say(&l, 0x55, 3).await;
        lines.push(l);
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    a.say(&la, 0x11, 10).await;
    assert!(b.hears(|p| p == [0x11; 160]).await && c.hears(|p| p == [0x11; 160]).await);
    assert!(!a.hears(|p| p == [0x55; 160]).await, "they only listen");
    a.hang_up(&mut la).await;
    b.is_hung_up_on().await;
    c.is_hung_up_on().await;
}

// --- calls controlled through the API -------------------------------------------------------------

fn from_200_to_201() -> OriginateRequest {
    OriginateRequest {
        direction: Direction::Internal,
        from_ref: "sip:200@pbx".into(),
        to_ref: "sip:201@pbx".into(),
        idempotency_key: None,
    }
}

#[tokio::test]
async fn the_api_places_holds_transfers_and_ends_calls() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b, c) = (pbx.phone("200").await, pbx.phone("201").await, pbx.phone("202").await);
    let routing = &pbx.server.svc.routing;
    let id = routing.originate(pbx.tenant, from_200_to_201()).await.unwrap().base.id;
    let la = a.pick_up(&a.rings().await).await; // the person who clicked picks up first
    let lb = b.pick_up(&b.rings().await).await;
    pbx.call_becomes(CallState::Answered).await;
    can_talk(&a, &la, &b, &lb).await;

    routing.hold(pbx.tenant, id).await.unwrap();
    a.drain_audio().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(a.hears(|p| p.iter().any(|x| *x != p[0])).await, "music on hold");
    routing.resume(pbx.tenant, id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    can_talk(&a, &la, &b, &lb).await;

    routing
        .transfer(pbx.tenant, id, "sip:202@pbx".into(), TransferType::Blind, Some("sip:201@pbx".into()))
        .await
        .unwrap();
    b.is_hung_up_on().await;
    let lc = c.pick_up(&c.rings().await).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    can_talk(&a, &la, &c, &lc).await;

    routing.hangup(pbx.tenant, id, None).await.unwrap();
    a.is_hung_up_on().await;
    c.is_hung_up_on().await;
    pbx.call_becomes(CallState::Ended).await;
}

#[tokio::test]
async fn a_call_placed_for_an_absent_phone_fails() {
    let pbx = Pbx::new(Options::default()).await;
    let routing = &pbx.server.svc.routing;
    routing.originate(pbx.tenant, from_200_to_201()).await.unwrap();
    pbx.call_becomes(CallState::Failed).await;
}

// --- who is calling -------------------------------------------------------------------------------

/// The events of a type so far.
async fn events_of(pbx: &Pbx, name: &str) -> Vec<serde_json::Value> {
    let all = pbx.store.peek_outbox(10_000).await.unwrap();
    all.into_iter().map(|r| r.event).filter(|e| e["type"] == name).collect()
}

#[tokio::test]
async fn a_rule_can_ask_who_is_calling() {
    use commos_core::entities::document::{Policy, PolicyEffect};
    let pbx = Pbx::new(Options::default()).await;
    pbx.extension("200", "sip:200@pbx").await;
    let (a, carrier) = (pbx.phone("200").await, Phone::new("carrier", pbx.addr).await);
    pbx.trunk(&carrier, false).await;
    let mut user = commos_core::entities::user::User::new(pbx.tenant, "Ada");
    user.state = commos_core::entities::user::UserState::Active;
    let rule = Policy {
        base: EntityBase::new(pbx.tenant),
        subject: "extension:200".into(),
        effect: PolicyEffect::RequireIdentity,
        conditions: serde_json::json!({"destinations": ["NATIONAL"]}).as_object().cloned(),
        priority: None,
    };
    pbx.commit(Tx { users: vec![user.clone()], documents: vec![Doc::of(&rule).unwrap()], ..Default::default() }).await;
    pbx.server.svc.identities.set_pin(pbx.tenant, user.base.id, Some("2468")).await.unwrap();

    let mut la = a.dial("4155551234").await;
    a.connected(&mut la).await; // to be asked
    for key in [1, 1, 1, 1, 11, 2, 4, 6, 8, 11] {
        a.press(&la, key).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        if key == 11 {
            tokio::time::sleep(Duration::from_millis(1500)).await; // told it is wrong, and asked again
        }
    }
    let invite = carrier.expect("INVITE").await;
    let lc = carrier.pick_up(&invite).await;
    can_talk(&a, &la, &carrier, &lc).await;
    a.hang_up(&mut la).await;
    carrier.is_hung_up_on().await;
    pbx.call_becomes(CallState::Ended).await;
    let mut cdrs = Vec::new();
    for _ in 0..50 {
        cdrs = pbx.store.list_cdrs(pbx.tenant, 10, None).await.unwrap().items;
        if !cdrs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cdrs[0].user_id, Some(user.base.id), "it is their call");
    assert_eq!(events_of(&pbx, "AuthenticationFailed").await.len(), 1);

    // Nobody has to say who they are to get help.
    a.dial("911").await;
    assert!(carrier.expect("INVITE").await.request_uri().unwrap().starts_with("sip:911@"));
    let started = events_of(&pbx, "CallStarted").await;
    let emergencies = started.iter().filter(|e| e["data"]["emergency"] == true).count();
    assert_eq!((started.len(), emergencies), (2, 1));
}

#[tokio::test]
async fn phones_are_noticed_coming_and_going() {
    let pbx = Pbx::new(Options { voicemail: false, ..Default::default() }).await;
    let a = pbx.phone("200").await;
    a.register().await; // still there
    tokio::time::sleep(Duration::from_millis(100)).await;
    let came = events_of(&pbx, "RegistrationSucceeded").await;
    assert_eq!(came.len(), 1);
    assert_eq!(came[0]["data"]["extension"], "200");
    pbx.server.svc.registrations.register(pbx.tenant, "sip:201@pbx".into(), "sip:201@127.0.0.1:9".into(), None, 1, None);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    pbx.server.svc.phones.sweep().await;
    let left = events_of(&pbx, "RegistrationLost").await;
    assert_eq!(left.len(), 1, "one ran out, and the other is still there");
    assert_eq!(left[0]["data"]["extension"], "201");
}

#[tokio::test]
async fn how_well_a_call_could_be_heard_is_on_its_record() {
    let pbx = Pbx::new(Options::default()).await;
    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let (mut la, _lb) = on_a_call(&a, &b).await;
    a.say(&la, 0x55, 300).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.hang_up(&mut la).await;
    b.is_hung_up_on().await;
    let call = pbx.call_becomes(CallState::Ended).await;
    assert_eq!(call.answered_by.as_deref(), Some("201"));
    let quality = call.quality.expect("enough was said to judge by");
    assert!(quality.packet_loss < 5.0, "{quality:?}");
    assert_eq!(events_of(&pbx, "MediaQualityReported").await.len(), 1);
}

/// Let a phone that knows only UDP use a connection.
fn carry(stream: crate::tls::Stream, udp: UdpSocket, phone: SocketAddr) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut from, mut to) = tokio::io::split(stream);
    let udp = Arc::new(udp);
    let back = udp.clone();
    tokio::spawn(async move {
        let mut framer = crate::sip::transport::StreamFramer::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            framer.push(&buf[..n]);
            while let crate::sip::transport::Frame::Message(m) = framer.next_message() {
                back.send_to(&m, phone).await.unwrap();
            }
        }
    });
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        while let Ok(n) = udp.recv(&mut buf).await {
            if to.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
    });
}

#[tokio::test]
async fn a_phone_can_use_a_connection() {
    let pbx = Pbx::new(Options::default()).await;
    // Find a free port for it.
    let at = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    tokio::spawn(crate::sip::stream::listen(pbx.exchange.clone(), at, None));
    let mut tcp = tokio::net::TcpStream::connect(at).await;
    for _ in 0..50 {
        if tcp.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        tcp = tokio::net::TcpStream::connect(at).await;
    }
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = Phone::new("201", udp.local_addr().unwrap()).await;
    carry(Box::new(tcp.unwrap()), udp, b.sip.local_addr().unwrap());
    b.register().await;
    let a = pbx.phone("200").await;

    let mut la = a.dial("201").await;
    let invite = b.rings().await;
    assert!(invite.header("Via").unwrap().starts_with("SIP/2.0/TCP"), "{:?}", invite.header("Via"));
    let lb = b.pick_up(&invite).await;
    a.connected(&mut la).await;
    can_talk(&a, &la, &b, &lb).await;
    a.hang_up(&mut la).await;
    b.is_hung_up_on().await;

    let mut lb = b.dial("200").await;
    let la = a.pick_up(&a.rings().await).await;
    b.connected(&mut lb).await;
    can_talk(&a, &la, &b, &lb).await;
    b.hang_up(&mut lb).await;
    a.is_hung_up_on().await;
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn a_carrier_can_be_reached_over_an_encrypted_connection() {
    use crate::tls;
    let authority = tls::authority().unwrap();
    let wanted = tls::Wanted { subject: "carrier", names: &["localhost".into()], days: 1, server: true };
    let made = tls::issue(&authority, &wanted).unwrap();
    let served = tls::Served::new(made.pair.chain.as_bytes(), made.pair.key.as_bytes()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let pbx = Pbx::new(Options { tls: tls::Client::trusting(&authority.chain), ..Default::default() }).await;
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let carrier = Phone::new("carrier", udp.local_addr().unwrap()).await;
    pbx.trunk_at(format!("sip:localhost:{port};transport=tls"), true).await;
    pbx.did("+14155550100", "sip:200@pbx").await;
    let (tcp, _) = listener.accept().await.unwrap();
    let stream = tokio_rustls::TlsAcceptor::from(served.server_config()).accept(tcp).await.unwrap();
    carry(Box::new(stream), udp, carrier.sip.local_addr().unwrap());

    let login = carrier.expect("REGISTER").await;
    assert!(login.header("Via").unwrap().starts_with("SIP/2.0/TLS"));
    assert!(login.contact_uri().unwrap().contains("transport=tls"), "{:?}", login.contact_uri());
    carrier.respond(&login, 200, "").await;

    // Both ways over the one connection, and what is said is encrypted too.
    let a = pbx.phone("200").await;
    let mut out = a.dial("4155551234").await;
    let invite = carrier.rings().await;
    let sdp = std::str::from_utf8(invite.body()).unwrap();
    assert!(sdp.contains("RTP/SAVP") && sdp.contains("a=crypto:"), "{sdp}");
    carrier.respond(&invite, 486, "").await;
    a.refused(&mut out, 486).await;

    let mut inbound = carrier.dial("+14155550100").await;
    let la = a.pick_up(&a.rings().await).await;
    carrier.connected(&mut inbound).await;
    can_talk(&a, &la, &carrier, &inbound).await;
    carrier.hang_up(&mut inbound).await;
    a.is_hung_up_on().await;
}

#[tokio::test]
async fn two_organisations_share_a_box_without_noticing() {
    use commos_core::entities::document::Organisation;
    let pbx = Pbx::new(Options::default()).await;
    let theirs = Uuid::now_v7();
    let now = commos_core::common::Timestamp::now();
    let org: Organisation = serde_json::from_value(serde_json::json!({
        "id": theirs, "tenant_id": theirs, "version": 0,
        "created_at": now, "updated_at": now,
        "name": "Acme", "slug": "acme", "default_currency": "USD",
        "settings": {"sip_domain": "phones.acme.example"},
    }))
    .unwrap();
    let open = |tenant| {
        let services = Services { table: Arc::new(DialTable::new(pbx.store.clone(), tenant)), ..pbx.server.svc.clone() };
        Arc::new(SipServer::new(Settings { tenant, ..pbx.server.cfg.clone() }, services))
    };
    pbx.exchange.set_members(std::slice::from_ref(&org), open);
    pbx.exchange.set_members(std::slice::from_ref(&org), |_| panic!("it is there already"));

    let (a, b) = (pbx.phone("200").await, pbx.phone("201").await);
    let mut there = Vec::new();
    for (number, domain) in [("200", "phones.acme.example"), ("201", "acme.pbx.example")] {
        let p = Phone { domain: domain.into(), ..Phone::new(number, pbx.addr).await };
        p.register().await;
        there.push(p);
    }
    let [c, d] = &there[..] else { panic!() };

    // The same numbers, at the same time.
    let (mut la, lb) = on_a_call(&a, &b).await;
    let (mut lc, ld) = on_a_call(c, d).await;
    can_talk(c, &lc, d, &ld).await;
    can_talk(&a, &la, &b, &lb).await;
    a.hang_up(&mut la).await;
    b.is_hung_up_on().await;
    d.stays_quiet().await;
    can_talk(c, &lc, d, &ld).await;
    c.hang_up(&mut lc).await;
    d.is_hung_up_on().await;
    assert_eq!(pbx.calls().await.len(), 1);
    assert_eq!(pbx.store.list_calls(theirs, 9, None).await.unwrap().items.len(), 1);

    // Once they have left (and all is said about that call), their phones are strangers.
    d.stays_quiet().await;
    pbx.exchange.set_members(&[], open);
    c.dial("201").await;
    d.stays_quiet().await;
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn a_browser_calls_and_is_called() {
    use crate::sip::webrtc::fake::Browser;

    let pbx = Pbx::new(Options::default()).await;
    pbx.extension("200", "extension:200").await;
    pbx.extension("201", "extension:201").await;
    pbx.store.put_sip_credential(pbx.tenant, "200", "pw").await.unwrap();
    let desk = pbx.phone("201").await;

    let (tx, mut said) = mpsc::channel(32);
    let flow = Responder::Stream { tx, peer: "127.0.0.1:1".parse().unwrap(), wire: Wire::Ws };
    let send = |m: String| {
        let (exchange, flow) = (pbx.exchange.clone(), flow.clone());
        async move { exchange.handle(&flow, m.as_bytes()).await.unwrap() }
    };
    let request = |method: &str, uri: &str, to: &str, call: &str, cseq: u32, auth: Option<String>, body: Option<&str>| {
        let mut headers = vec![
            ("Via", format!("SIP/2.0/WS x.invalid;branch={}", message::branch())),
            ("From", "\"Ann\" <sip:200@127.0.0.1>;tag=w".to_string()),
            ("To", to.to_string()),
            ("Call-ID", call.to_string()),
            ("CSeq", format!("{cseq} {method}")),
            ("Contact", "<sip:web@x.invalid;transport=ws>".into()),
        ];
        headers.extend(auth.map(|a| ("Authorization", a)));
        message::request(method, uri, &headers, body.map(|b| ("application/sdp", b)))
    };
    async fn next(said: &mut mpsc::Receiver<Vec<u8>>, want: impl Fn(&SipMessage) -> bool) -> SipMessage {
        loop {
            let m = tokio::time::timeout(PATIENCE, said.recv()).await.expect("something was said").unwrap();
            let m = message::parse(&m).unwrap();
            if want(&m) {
                return m;
            }
        }
    }
    let password = |challenged: &SipMessage, method: &str, uri: &str| {
        use md5::{Digest, Md5};
        let md5 = |s: String| Md5::digest(s).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let c = challenged.header("WWW-Authenticate").unwrap();
        let get = |k: &str| c.split(&format!("{k}=\"")).nth(1).unwrap().split('"').next().unwrap().to_string();
        let (realm, nonce) = (get("realm"), get("nonce"));
        let response = md5(format!("{}:{nonce}:{}", md5(format!("200:{realm}:pw")), md5(format!("{method}:{uri}"))));
        format!("Digest username=\"200\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{response}\"")
    };

    // Even here, where phones need none, a browser is asked for its password.
    let (me, home) = ("<sip:200@127.0.0.1>", "sip:127.0.0.1");
    send(request("REGISTER", home, me, "r", 1, None, None)).await;
    let asked = next(&mut said, |m| m.status() == Some(401)).await;
    send(request("REGISTER", home, me, "r", 2, Some(password(&asked, "REGISTER", home)), None)).await;
    next(&mut said, |m| m.status() == Some(200)).await;

    // It calls a desk phone.
    let mut browser = Browser::new(true).await;
    let (uri, to) = ("sip:201@127.0.0.1", "<sip:201@127.0.0.1>");
    send(request("INVITE", uri, to, "c", 1, None, Some(&browser.sdp()))).await;
    let asked = next(&mut said, |m| m.status() == Some(401)).await;
    send(request("INVITE", uri, to, "c", 2, Some(password(&asked, "INVITE", uri)), Some(&browser.sdp()))).await;
    let invite = desk.rings().await;
    let offered = String::from_utf8_lossy(invite.body()).into_owned();
    assert!(offered.contains("RTP/AVP 0 8 126\r\n"), "only what a phone understands: {offered}");
    let mut line = desk.pick_up(&invite).await;
    let ok = next(&mut said, |m| m.status() == Some(200)).await;
    let answer = String::from_utf8_lossy(ok.body()).into_owned();
    assert!(answer.contains("UDP/TLS/RTP/SAVPF 0 ") && answer.contains("a=setup:passive") && answer.contains("a=mid:audio"));
    send(request("ACK", uri, ok.header("To").unwrap(), "c", 2, None, None)).await;
    browser.connect(&answer).await;
    browser.say(&Phone::rtp_packet(1, 0, &[0x31; 160])).await;
    assert!(desk.hears(|a| a == [0x31; 160]).await);
    desk.say(&line, 0x32, 1).await;
    assert_eq!(browser.hear().await[12..], [0x32; 160]);
    desk.hang_up(&mut line).await;
    next(&mut said, |m| m.method() == Some("BYE")).await;

    // And the desk phone calls it. Its own desk phone rings too.
    let other = pbx.phone("200").await;
    let mut line = desk.dial("200").await;
    other.rings().await;
    let invite = next(&mut said, |m| m.method() == Some("INVITE")).await;
    let offer = String::from_utf8_lossy(invite.body()).into_owned();
    assert!(offer.contains("a=setup:actpass") && offer.contains("a=ice-lite"));
    let mut browser = Browser::new(false).await;
    let sdp = browser.sdp().replace(" 111 0 8 110 126", " 0 101").replace("actpass", "active");
    let mut r = "SIP/2.0 200 OK\r\n".to_string();
    for h in ["Via", "From", "Call-ID", "CSeq"] {
        r += &format!("{h}: {}\r\n", invite.header(h).unwrap());
    }
    r += &format!("To: {};tag=w\r\nContact: <sip:web@x.invalid;transport=ws>\r\nContent-Length: {}\r\n\r\n{sdp}",
        invite.header("To").unwrap(), sdp.len());
    send(r).await;
    next(&mut said, |m| m.method() == Some("ACK")).await;
    other.expect("CANCEL").await;
    desk.connected(&mut line).await;
    browser.connect(&offer).await;
    desk.say(&line, 0x33, 1).await;
    assert_eq!(browser.hear().await[12..], [0x33; 160]);
    browser.say(&Phone::rtp_packet(1, 0, &[0x34; 160])).await;
    assert!(desk.hears(|a| a == [0x34; 160]).await);
}
