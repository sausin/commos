//! The SIP server: the front door a phone talks to, and a back-to-back user agent (Volume 7).
//!
//! Every call runs on a task of its own ([`call`]) that owns the parties' audio and takes the caller
//! from destination to destination — ring a phone, play a menu, wait in a queue — until somebody
//! hangs up. The receive loop only parses a message and passes it to whoever it is for:
//!
//! - a response goes to the client transaction waiting for it ([`uac`]), found by Via branch;
//! - a request within a call goes to that [`dialog::Dialog`], found by Call-ID, which answers it
//!   and tells the call's task what happened;
//! - a new INVITE starts a call ([`invite`]); REGISTER and the rest are in [`handlers`].
//!
//! Everything CommOS sends over UDP leaves from the SIP port itself, so replies come back through
//! the same firewall and NAT openings the phones and carriers already use.
//!
//! A malformed datagram is logged at debug and dropped; it must never break the receive loop.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::Duration;

use commos_core::common::Uuid;

use crate::config::OnDecline;
use crate::control::dialtable::DialTable;
use crate::control::ivr::IvrService;
use crate::control::objects::ObjectService;
use crate::control::recordings::RecordingService;
use crate::control::registrations::RegistrationRegistry;
use crate::control::provisioning::Provisioning;
use crate::control::ringing::RingingService;
use crate::control::routing::Routing;
use crate::control::trunking::TrunkingService;
use crate::control::voicemail::VoicemailService;
use crate::store::Store;

use super::message::{self, SipMessage};
use super::transport::Responder;
use super::{sdes, srtp};

mod auth; // digest auth: nonce issue/replay-guard + challenge
mod call; // one call, from first ring to hangup
mod control; // calls placed and changed through the API
mod conference; // conference rooms and announcements to a group
mod dialog; // one party's signalling: identifiers, in-call requests, BYE
mod dial; // ringing phones and trunks
mod features; // feature codes, call flows and calling rules
mod handlers; // REGISTER, and requests within a call
mod invite; // a new call arriving
mod lamps; // busy lamps and message counts, for phones that subscribe
mod menu; // IVR menus
mod parking; // parking calls, taking over ones that ring or are parked, intercom
mod party; // one party: signalling + audio + codec
mod queue; // waiting in a queue
mod routing; // what a dialled number means; which trunk to use
mod sdp; // session descriptions
#[cfg(test)]
mod tests;
mod transfer; // a phone handing its call to somebody else
mod trunks; // staying in touch with carriers, and recognising their calls
mod uac; // requests CommOS sends, and waiting for the answers
mod voicemail; // leaving and listening to messages, message-waiting lamps

use call::Event;
use dialog::Dialog;

/// Largest UDP SIP datagram we accept (the UDP ceiling; ample for INVITE+SDP).
const MAX_DATAGRAM: usize = 65_535;

/// Wall-clock length of one "ring" of the standard ringback cadence (~2 s on + ~4 s off). The
/// configured `no_answer_rings` is multiplied by this to get the no-answer timeout, so the
/// operator can reason in rings while the wait is measured in time.
pub const RING: Duration = Duration::from_secs(6);

/// RFC 3261 §17.1.1 initial retransmit interval (T1). Over UDP a message is re-sent at T1, 2·T1,
/// 4·T1 … (capped at [`T2`]) until it is answered.
const T1: Duration = Duration::from_millis(500);
/// RFC 3261 retransmit interval ceiling (T2).
const T2: Duration = Duration::from_secs(4);
/// How long the answer to an INVITE is worth repeating (RFC 3261 timers H and B, 64·T1).
const INVITE_LIFETIME: Duration = Duration::from_secs(32);
/// How long to try to get any other request answered.
const NON_INVITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-nonce replay-protection state: expiry plus the highest digest nonce-count (`nc`) we have
/// already accepted for it. A captured, validly-signed request cannot be replayed because its
/// `nc` is no longer strictly greater than what we have seen (or, for clients that send no
/// `nc`, the nonce is consumed single-use on first success).
#[derive(Clone, Copy)]
struct NonceState {
    exp: i64,
    highest_nc: u32,
}

/// How this node behaves as a phone system. See the config options of the same names.
pub struct Settings {
    /// IP phones reach us at: advertised in SDP, `Via` and `Contact`.
    pub media_ip: IpAddr,
    /// Our address as seen from the internet, for carriers, when a router stands in between.
    pub external_ip: Option<IpAddr>,
    /// The tenant every request on this ingress is attributed to.
    pub tenant: Uuid,
    /// Require SIP digest auth on REGISTER/INVITE (Volume 9). Auth is *additionally* required
    /// for any request from an untrusted (public) source address regardless of this flag, so an
    /// internet-reachable SIP port is never open to unauthenticated REGISTER/INVITE.
    pub require_auth: bool,
    pub realm: String,
    pub record_calls: bool,
    pub voicemail_enabled: bool,
    pub on_decline: OnDecline,
    /// How long an extension rings before the call is given up or goes to voicemail.
    pub no_answer: Duration,
    /// Home country code (digits).
    pub default_cc: String,
    /// Extra numbers to treat as emergency calls.
    pub emergency_numbers: Vec<String>,
    /// Encrypt audio (SRTP) with parties whose signalling is encrypted.
    pub srtp: bool,
    /// Offer SRTP to carriers too.
    pub trunk_srtp: bool,
    /// Directory of prompt files (`<sounds_dir>/en/<name>.ulaw`).
    pub sounds_dir: String,
    /// The operator's display-name file. Read per call so edits apply live.
    pub display_name_file: String,
    pub music_on_hold: bool,
    /// For opening hours that do not name one of their own.
    pub timezone: Option<String>,
}

/// The rest of the platform, as the SIP server uses it.
pub struct Services {
    pub registrations: RegistrationRegistry,
    pub routing: Routing,
    pub store: Arc<dyn Store>,
    pub table: Arc<DialTable>,
    pub recordings: RecordingService,
    pub voicemails: VoicemailService,
    pub ivrs: IvrService,
    pub objects: ObjectService,
    pub moh: Arc<super::moh::MohSource>,
    pub trunking: TrunkingService,
    pub ringing: RingingService,
    pub provisioning: Provisioning,
    pub phones: crate::control::phones::Phones,
    pub identities: crate::control::identities::Identities,
}

pub struct SipServer {
    cfg: Settings,
    svc: Services,
    /// The SIP socket, once bound: everything sent over UDP leaves from here.
    udp: OnceLock<Arc<UdpSocket>>,
    /// Client transactions waiting for a response, by Via branch.
    waiting: Mutex<HashMap<String, mpsc::UnboundedSender<SipMessage>>>,
    /// Every party's signalling, by SIP `Call-ID`.
    dialogs: Mutex<HashMap<String, Arc<Dialog>>>,
    /// How to reach each live call's task.
    calls: Mutex<HashMap<Uuid, mpsc::UnboundedSender<Event>>>,
    /// Extensions that are on a call right now, and on how many.
    lines: Mutex<HashMap<String, u32>>,
    /// The gateways we are in touch with.
    trunks: Mutex<HashMap<Uuid, trunks::Watched>>,
    /// Nonces we have issued → their replay-protection state. In-memory; a restart re-challenges.
    nonces: Mutex<HashMap<String, NonceState>>,
    /// Per-call counter that spreads calls over a hunt group's members.
    rotation: std::sync::atomic::AtomicUsize,
    zone: jiff::tz::TimeZone,
    lamps: lamps::Lamps,
}

impl SipServer {
    pub fn new(cfg: Settings, svc: Services) -> Self {
        SipServer {
            zone: crate::control::flow::default_zone(cfg.timezone.as_deref()),
            cfg,
            svc,
            udp: OnceLock::new(),
            waiting: Mutex::default(),
            dialogs: Mutex::default(),
            calls: Mutex::default(),
            lines: Mutex::default(),
            trunks: Mutex::default(),
            nonces: Mutex::default(),
            rotation: Default::default(),
            lamps: Default::default(),
        }
    }

    /// Bind `bind` and serve SIP over UDP forever. Returns only if the socket cannot be bound.
    /// Shared behind an [`Arc`] so the same server also drives the TLS ingress ([`super::tls`]).
    pub async fn run(self: Arc<Self>, bind: SocketAddr) -> std::io::Result<()> {
        self.serve(UdpSocket::bind(bind).await?).await
    }

    async fn serve(self: Arc<Self>, socket: UdpSocket) -> std::io::Result<()> {
        let socket = Arc::new(socket);
        if let Ok(local) = socket.local_addr() {
            tracing::info!(addr = %local, "SIP signalling listening (UDP)");
        }
        let _ = self.udp.set(socket.clone());

        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            let (len, src) = match socket.recv_from(&mut buf).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::debug!(error = %e, "SIP recv_from error; continuing");
                    continue;
                }
            };
            // On a task of its own, so one slow request (a digest lookup, a full disk) cannot hold
            // up everybody else's.
            let resp = Responder::Udp { socket: socket.clone(), dst: src };
            let datagram = buf[..len].to_vec();
            let server = self.clone();
            tokio::spawn(async move {
                if let Err(e) = server.handle(&resp, &datagram).await {
                    tracing::debug!(error = %e, %src, "dropping SIP datagram");
                }
            });
        }
    }

    /// Parse and dispatch one received SIP message, replying via `resp`. The same path serves a
    /// UDP datagram and a message framed off a TLS stream ([`super::tls`]).
    pub(crate) async fn handle(self: &Arc<Self>, resp: &Responder, bytes: &[u8]) -> std::io::Result<()> {
        let src = resp.peer();
        let msg = match message::parse(bytes) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, %src, "unparseable SIP message");
                return Ok(());
            }
        };
        let Some(method) = msg.method() else {
            self.on_response(resp, msg).await;
            return Ok(());
        };
        tracing::debug!(%method, %src, call_id = msg.call_id().unwrap_or(""), "SIP request");
        match method {
            "REGISTER" => self.on_register(resp, &msg).await,
            "OPTIONS" => self.reply(resp, &msg, 200, "OK").await,
            "INVITE" => self.on_invite(resp, msg).await,
            "ACK" => {
                if let Some(d) = self.dialog_of(&msg) {
                    d.acked(&msg);
                }
                Ok(())
            }
            "BYE" => self.on_bye(resp, &msg).await,
            "CANCEL" => self.on_cancel(resp, &msg).await,
            "INFO" => self.on_info(resp, &msg).await,
            "SUBSCRIBE" => self.on_subscribe(resp, &msg).await,
            "REFER" => self.on_refer(resp, &msg).await,
            other => {
                tracing::info!(method = %other, %src, "SIP method not implemented");
                self.reply(resp, &msg, 501, "Not Implemented").await
            }
        }
    }

    async fn reply(
        &self,
        resp: &Responder,
        msg: &SipMessage,
        status: u16,
        reason: &str,
    ) -> std::io::Result<()> {
        resp.send(message::response(msg, status, reason).as_bytes())
            .await
    }

    fn dialog_of(&self, msg: &SipMessage) -> Option<Arc<Dialog>> {
        self.dialogs.lock().expect("dialogs").get(msg.call_id()?).cloned()
    }

    /// `ip:port` that whoever is reached over `flow` reaches this server's SIP port at.
    fn sip_addr(&self, flow: &Responder) -> SocketAddr {
        let port = self.udp.get().and_then(|s| s.local_addr().ok()).map_or(5060, |a| a.port());
        SocketAddr::new(self.ip_towards(flow), port)
    }

    /// Our `Contact`, for `user`, on the connection it will be used from.
    fn contact(&self, user: &str, flow: &Responder) -> String {
        let addr = self.sip_addr(flow);
        let host = match flow {
            Responder::Stream { .. } => format!("{};transport=tls", addr.ip()),
            Responder::Udp { .. } if addr.port() == 5060 => addr.ip().to_string(),
            Responder::Udp { .. } => addr.to_string(),
        };
        format!("<sip:{user}@{host}>")
    }

    /// Whether an extension is on a call.
    fn on_a_call(&self, number: &str) -> bool {
        self.lines.lock().expect("lines").contains_key(number)
    }
}

/// The user-part of a SIP URI: `sip:200@example.com` → `200`. Tolerates a leading `<` and
/// the `sip:`/`sips:`/`tel:` schemes. Returns `None` for a domain-only URI (no `@`).
fn user_part(uri: &str) -> Option<&str> {
    let s = uri
        .trim()
        .trim_start_matches('<')
        .trim_start_matches("sips:")
        .trim_start_matches("sip:")
        .trim_start_matches("tel:");
    let user = s.split_once('@')?.0.split(';').next()?.trim();
    if user.is_empty() {
        None
    } else {
        Some(user)
    }
}

/// Sanitise operator-provided text into a SIP display-name **quoted-string** payload (without the
/// surrounding quotes): drop control characters (so it can't inject headers), escape `\` and `"`
/// per RFC 3261, and cap the length so a stray huge line can't bloat every INVITE.
fn sip_display_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_control() {
            continue;
        }
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
        if out.len() >= 64 {
            break;
        }
    }
    out.trim().to_string()
}

/// Build a CommOS outbound-leg `From` header value, prefixing the configurable display name (the
/// text a called phone shows as the calling party) when one is set. `tag` is the leg's from-tag.
/// With no display name it is the bare `<sip:commos@host>;tag=…` as before.
fn commos_from_header(media_ip: IpAddr, display: Option<&str>, tag: &str) -> String {
    match display {
        Some(d) if !d.is_empty() => format!("\"{d}\" <sip:commos@{media_ip}>;tag={tag}"),
        _ => format!("<sip:commos@{media_ip}>;tag={tag}"),
    }
}

/// Build the outbound-leg `From` that presents the **caller's** identity to a bridged callee, so
/// the callee's phone shows who is really calling (its number, and its display name when the caller
/// supplied one) rather than the bare "commos" service identity. `number` is the caller's
/// user-part; the URI host is CommOS (`media_ip`), since the B2BUA is the caller's contact. `tag`
/// is the outbound leg's from-tag. Falls back to the plain service `From` when the caller has no
/// usable number (so an anonymous/malformed caller still gets a well-formed header).
fn caller_from_header(
    media_ip: IpAddr,
    number: Option<&str>,
    display: Option<&str>,
    tag: &str,
) -> String {
    let Some(number) = number.filter(|n| !n.is_empty()) else {
        return commos_from_header(media_ip, display, tag);
    };
    match display {
        Some(d) if !d.is_empty() => format!("\"{d}\" <sip:{number}@{media_ip}>;tag={tag}"),
        _ => format!("<sip:{number}@{media_ip}>;tag={tag}"),
    }
}

/// Extract the display-name (the quoted or bare text before the `<uri>`) from a `From`/`To` header
/// value, sanitized for re-emission. Returns `None` when there is no display name (a bare
/// `<sip:…>` or `sip:…` value). Used to carry the caller's name through to the bridged callee.
fn header_display_name(value: &str) -> Option<String> {
    let v = value.trim();
    let raw = if let Some(rest) = v.strip_prefix('"') {
        // Quoted form: "Alice" <sip:…>. Take up to the closing quote.
        rest.split('"').next().unwrap_or("")
    } else if let Some(idx) = v.find('<') {
        // Unquoted display name before the angle-bracketed URI (e.g. `Alice <sip:…>`).
        &v[..idx]
    } else {
        // Bare URI (`sip:100@host` or `<sip:100@host>`): no display name.
        ""
    };
    let name = sip_display_name(raw);
    (!name.is_empty()).then_some(name)
}

/// Answer a peer's SDES key: generate CommOS's own fresh key and the [`srtp::SrtpSession`] for
/// that leg — `inbound` decrypts what the peer sends (its key), `outbound` encrypts what CommOS
/// sends (our key). Returns the `a=crypto` attribute to advertise back (echoing the peer's tag).
fn srtp_answer(theirs: &sdes::CryptoAttr) -> (sdes::CryptoAttr, srtp::SrtpSession) {
    let (their_key, their_salt) = srtp::split_key_salt(&theirs.key_salt);
    let ours = srtp::random_key_salt();
    let (our_key, our_salt) = srtp::split_key_salt(&ours);
    let session = srtp::SrtpSession {
        inbound: srtp::SrtpContext::new(&their_key, &their_salt),
        outbound: srtp::SrtpContext::new(&our_key, &our_salt),
    };
    (
        sdes::CryptoAttr {
            tag: theirs.tag,
            key_salt: ours,
        },
        session,
    )
}

/// Pair a peer's SDES key (from its SDP answer) with the key CommOS **offered** it, into the
/// [`srtp::SrtpSession`] for that leg: `inbound` decrypts the peer's key, `outbound` encrypts with
/// the offered key. Used for the callee/carrier leg, where CommOS is the offerer.
fn srtp_offered(
    offered: &[u8; srtp::KEY_SALT_LEN],
    theirs: &sdes::CryptoAttr,
) -> srtp::SrtpSession {
    let (their_key, their_salt) = srtp::split_key_salt(&theirs.key_salt);
    let (our_key, our_salt) = srtp::split_key_salt(offered);
    srtp::SrtpSession {
        inbound: srtp::SrtpContext::new(&their_key, &their_salt),
        outbound: srtp::SrtpContext::new(&our_key, &our_salt),
    }
}

/// Resolve a contact URI (`sip:200@192.168.1.5:5060`) to the socket address to send requests
/// to. Parses `host[:port]` (default port 5060), returning a literal IP directly and falling
/// back to async DNS for hostnames. Best-effort: returns `None` if nothing resolves.
pub(crate) async fn resolve_contact_addr(contact_uri: &str) -> Option<SocketAddr> {
    let after_scheme = contact_uri
        .trim()
        .trim_start_matches('<')
        .trim_start_matches("sips:")
        .trim_start_matches("sip:");
    // Drop any userinfo (`user@`) then any URI parameters / headers / closing bracket.
    let host_part = match after_scheme.rsplit_once('@') {
        Some((_, h)) => h,
        None => after_scheme,
    };
    let host_port = host_part
        .split([';', '?', '>'])
        .next()
        .unwrap_or(host_part)
        .trim();
    if host_port.is_empty() {
        return None;
    }

    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(p) => (h, p),
            // A colon that is not a port (e.g. an unbracketed IPv6) → treat whole as host.
            Err(_) => (host_port, 5060),
        },
        None => (host_port, 5060),
    };

    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    // The SIP socket is IPv4.
    let mut found = tokio::net::lookup_host((host, port)).await.ok()?;
    found.find(SocketAddr::is_ipv4)
}

/// Extract the first `sip:`/`sips:`/`tel:` URI from a header value (prefer the
/// angle-bracketed `<...>` form).
pub(crate) fn extract_uri(value: &str) -> Option<String> {
    if let (Some(a), Some(b)) = (value.find('<'), value.find('>')) {
        if a < b {
            return Some(value[a + 1..b].trim().to_string());
        }
    }
    let v = value.trim();
    for scheme in ["sips:", "sip:", "tel:"] {
        if let Some(i) = v.find(scheme) {
            let rest = &v[i..];
            let end = rest
                .find(|c: char| c == ';' || c == '>' || c.is_whitespace())
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
    }
    None
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn user_part_extracts_and_rejects_domain_only() {
        assert_eq!(user_part("sip:200@example.com"), Some("200"));
        assert_eq!(user_part("<sip:alice@host:5060>"), Some("alice"));
        assert_eq!(user_part("tel:+15551230000@carrier"), Some("+15551230000"));
        assert_eq!(user_part("sip:example.com"), None);
    }

    #[test]
    fn commos_from_header_carries_optional_display_name() {
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        // No display name → the bare identity, exactly as before.
        assert_eq!(
            commos_from_header(ip, None, "abc"),
            "<sip:commos@10.0.0.5>;tag=abc"
        );
        // With a display name → a quoted display-name prefix the phone renders as the caller.
        assert_eq!(
            commos_from_header(ip, Some("Front Desk"), "abc"),
            "\"Front Desk\" <sip:commos@10.0.0.5>;tag=abc"
        );
        // An empty display name is treated as absent.
        assert_eq!(
            commos_from_header(ip, Some(""), "abc"),
            "<sip:commos@10.0.0.5>;tag=abc"
        );
    }

    #[test]
    fn caller_from_header_presents_caller_identity_to_the_callee() {
        let ip: IpAddr = "10.0.0.5".parse().unwrap();
        // Number + display name → the callee's phone shows the real caller, not "commos".
        assert_eq!(
            caller_from_header(ip, Some("100"), Some("Alice"), "tg"),
            "\"Alice\" <sip:100@10.0.0.5>;tag=tg"
        );
        // Number only → bare caller URI (still the caller's number, not the service identity).
        assert_eq!(
            caller_from_header(ip, Some("100"), None, "tg"),
            "<sip:100@10.0.0.5>;tag=tg"
        );
        // No usable number → fall back to the service `From` so the header is still well-formed.
        assert_eq!(
            caller_from_header(ip, None, Some("Anon"), "tg"),
            "\"Anon\" <sip:commos@10.0.0.5>;tag=tg"
        );
        assert_eq!(
            caller_from_header(ip, Some(""), None, "tg"),
            "<sip:commos@10.0.0.5>;tag=tg"
        );
    }

    #[test]
    fn header_display_name_extracts_quoted_bare_and_none() {
        assert_eq!(
            header_display_name("\"Alice\" <sip:100@host>;tag=x").as_deref(),
            Some("Alice")
        );
        assert_eq!(
            header_display_name("Bob <sip:101@host>").as_deref(),
            Some("Bob")
        );
        // A bare URI (quoted or angle-only) has no display name.
        assert_eq!(header_display_name("<sip:100@host>;tag=x"), None);
        assert_eq!(header_display_name("sip:100@host"), None);
        // CRLF injection in the display name is neutralised (sanitised).
        assert_eq!(
            header_display_name("\"Eve\r\nX: y\" <sip:1@h>").as_deref(),
            Some("EveX: y")
        );
    }

    #[test]
    fn via_header_is_reachable_and_carries_rport_and_a_magic_cookie_branch() {
        let sent_by: SocketAddr = "10.0.0.5:41000".parse().unwrap();
        let via = message::via_header(sent_by);
        assert!(
            via.starts_with("SIP/2.0/UDP 10.0.0.5:41000;rport;branch=z9hG4bK"),
            "reachable sent-by + rport + magic-cookie branch: {via}"
        );
        // A parsed request carrying this Via routes the response back to 10.0.0.5:41000 — never
        // the unreachable `commos.invalid` placeholder that loses the callee's answer.
        assert!(!via.contains("commos.invalid"));
    }

    #[test]
    fn sip_display_name_sanitizes_and_bounds() {
        // Control characters (incl. CRLF header-injection attempts) are dropped.
        assert_eq!(sip_display_name("Sales\r\nInjected: x"), "SalesInjected: x");
        // Quotes and backslashes are escaped per RFC 3261 quoted-string rules.
        assert_eq!(sip_display_name("A \"B\" \\C"), "A \\\"B\\\" \\\\C");
        // Length is bounded so a huge line can't bloat every INVITE.
        assert!(sip_display_name(&"x".repeat(500)).len() <= 64);
    }
}
