//! A browser's side of a call: what WebRTC asks for beyond the RTP that a phone sends.
//!
//! A browser first makes sure that it can reach the address it was given and is welcome there (ICE,
//! RFC 8445), then agrees on keys over the same path (DTLS-SRTP, RFC 5764), and only then sends audio,
//! which from there on is ordinary SRTP. All three arrive on the one socket, told apart by their first
//! byte (RFC 7983).
//!
//! We are reachable at an address of our own, so ours is the "lite" part of ICE: we only answer. The
//! key exchange proves itself by the certificate fingerprints in the session descriptions, which is
//! why those have to come over signalling that can be trusted.

#![cfg_attr(not(feature = "tls"), allow(dead_code))]

use std::net::{IpAddr, SocketAddr};

use hmac::{Hmac, Mac};

pub use imp::Rtc;

/// What our session description says about how to reach us and who we are.
#[derive(Clone, Debug)]
pub struct Terms {
    ufrag: String,
    password: String,
    fingerprint: &'static str,
    /// What the browser calls the audio part of the description.
    mid: String,
    /// Whether we are offering, and so may not say who begins.
    offering: bool,
}

/// The fingerprint of the other end's certificate: the kind, and its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    kind: String,
    value: Vec<u8>,
}

impl Fingerprint {
    /// From a session description.
    pub fn from_sdp(sdp: &str) -> Option<Fingerprint> {
        let line = sdp.lines().find_map(|l| l.trim().strip_prefix("a=fingerprint:"))?;
        let (kind, value) = line.trim().split_once(' ')?;
        let value = value.trim().split(':').map(|h| u8::from_str_radix(h, 16)).collect::<Result<_, _>>().ok()?;
        Some(Fingerprint { kind: kind.to_ascii_lowercase(), value })
    }

    #[cfg(any(feature = "tls", test))]
    fn is_of(&self, certificate: &[u8]) -> bool {
        use sha2::Digest;
        match self.kind.as_str() {
            "sha-256" => sha2::Sha256::digest(certificate)[..] == self.value[..],
            "sha-384" => sha2::Sha384::digest(certificate)[..] == self.value[..],
            "sha-512" => sha2::Sha512::digest(certificate)[..] == self.value[..],
            _ => false,
        }
    }
}

/// Whether a session description comes from a browser.
pub fn is_browser(sdp: &str) -> bool {
    sdp.lines().any(|l| {
        l.trim().strip_prefix("m=audio ").and_then(|m| m.split_whitespace().nth(1)).is_some_and(|p| p.contains("TLS/RTP/SAVP"))
    })
}

impl Terms {
    fn new(fingerprint: &'static str, offer: Option<&str>) -> Terms {
        let mid = offer.and_then(|s| s.lines().find_map(|l| l.trim().strip_prefix("a=mid:")));
        Terms {
            ufrag: random(4),
            password: random(16),
            fingerprint,
            mid: mid.unwrap_or("0").to_string(),
            offering: offer.is_none(),
        }
    }

    /// The lines that go below the audio's `m=` line.
    pub fn lines(&self, ip: IpAddr, port: u16) -> String {
        let Terms { ufrag, password, fingerprint, mid, .. } = self;
        let setup = if self.offering { "actpass" } else { "passive" };
        format!(
            "a=mid:{mid}\r\n\
             a=rtcp-mux\r\n\
             a=ice-ufrag:{ufrag}\r\n\
             a=ice-pwd:{password}\r\n\
             a=fingerprint:sha-256 {fingerprint}\r\n\
             a=setup:{setup}\r\n\
             a=candidate:1 1 udp 2130706431 {ip} {port} typ host\r\n\
             a=end-of-candidates\r\n"
        )
    }

    /// The lines that go above it.
    pub fn session_lines(&self) -> String {
        format!("a=group:BUNDLE {}\r\na=ice-lite\r\n", self.mid)
    }

    /// Answer a check of whether we are here (RFC 8489 §6.3.1), if it is from somebody who has read our
    /// description. The flag says whether this is the path to use from now on.
    fn answer_check(&self, request: &[u8], from: SocketAddr) -> Option<(Vec<u8>, bool)> {
        const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
        let len = usize::from(u16::from_be_bytes([*request.get(2)?, *request.get(3)?]));
        if request.len() != 20 + len || request[..2] != [0, 1] || request[4..8] != COOKIE {
            return None;
        }
        let (mut at, mut for_us, mut chosen, mut genuine) = (20, false, false, false);
        while at + 4 <= request.len() {
            let kind = u16::from_be_bytes([request[at], request[at + 1]]);
            let len = usize::from(u16::from_be_bytes([request[at + 2], request[at + 3]]));
            let value = request.get(at + 4..at + 4 + len)?;
            match kind {
                0x0006 => {
                    let (ours, _) = std::str::from_utf8(value).ok()?.split_once(':')?;
                    for_us = ours == self.ufrag;
                }
                0x0025 => chosen = true,
                0x0008 => {
                    // It covers everything before it, with the length as if it were the last.
                    let mut mac = self.mac();
                    mac.update(&request[..2]);
                    mac.update(&((at - 20 + 24) as u16).to_be_bytes());
                    mac.update(&request[4..at]);
                    genuine = mac.verify_slice(value).is_ok();
                    break; // whatever follows is not covered
                }
                _ => {}
            }
            at += 4 + len.next_multiple_of(4);
        }
        if !(for_us && genuine) {
            return None;
        }

        let mut r = vec![1, 1, 0, 0];
        r.extend_from_slice(&request[4..20]);
        let mask = &request[4..20];
        let ip = match from.ip() {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        let mut address = vec![0, if ip.len() == 4 { 1 } else { 2 }];
        address.extend(from.port().to_be_bytes().iter().zip(mask).map(|(a, b)| a ^ b));
        address.extend(ip.iter().zip(mask).map(|(a, b)| a ^ b));
        attribute(&mut r, 0x0020, &address);
        set_length(&mut r, 24);
        let mut mac = self.mac();
        mac.update(&r);
        let tag = mac.finalize().into_bytes();
        attribute(&mut r, 0x0008, &tag);
        set_length(&mut r, 8);
        let mut crc = flate2::Crc::new();
        crc.update(&r);
        attribute(&mut r, 0x8028, &(crc.sum() ^ 0x5354_554e).to_be_bytes());
        Some((r, chosen))
    }

    fn mac(&self) -> Hmac<sha1::Sha1> {
        <Hmac<sha1::Sha1> as Mac>::new_from_slice(self.password.as_bytes()).expect("any length will do")
    }
}

fn attribute(to: &mut Vec<u8>, kind: u16, value: &[u8]) {
    to.extend_from_slice(&kind.to_be_bytes());
    to.extend_from_slice(&(value.len() as u16).to_be_bytes());
    to.extend_from_slice(value);
}

/// Write a STUN message's length into it, as it will be with `more` bytes.
fn set_length(message: &mut [u8], more: usize) {
    let len = (message.len() - 20 + more) as u16;
    message[2..4].copy_from_slice(&len.to_be_bytes());
}

fn random(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::getrandom(&mut b).expect("the operating system has random numbers");
    b.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(not(feature = "tls"))]
mod imp {
    use super::*;
    use crate::sip::srtp::SrtpSession;
    use std::convert::Infallible;

    /// Never: this build cannot agree on keys with a browser.
    pub struct Rtc {
        pub terms: Terms,
        never: Infallible,
    }

    impl Rtc {
        pub fn new(_: Option<&str>) -> Option<Rtc> {
            None
        }

        pub fn expect(&mut self, _: &str) -> bool {
            match self.never {}
        }

        pub fn check(&mut self, _: &[u8], _: SocketAddr) -> Option<(Vec<u8>, bool)> {
            match self.never {}
        }

        pub fn agree(&mut self, _: &[u8], _: impl FnMut(&[u8])) -> Option<SrtpSession> {
            match self.never {}
        }

        pub async fn due(&self) {
            match self.never {}
        }

        pub fn again(&mut self, _: impl FnMut(&[u8])) {
            match self.never {}
        }
    }
}

#[cfg(feature = "tls")]
mod imp {
    use super::*;
    use crate::sip::srtp::{SrtpContext, SrtpSession};
    use dimpl::{Dtls, DtlsCertificate, Output, SrtpProfile};
    use std::sync::{Arc, OnceLock};
    use std::time::Instant;

    /// Who we are to browsers. New whenever we start; nobody has to recognise it, since its fingerprint
    /// is in every description.
    struct Identity {
        certificate: DtlsCertificate,
        fingerprint: String,
        config: Arc<dimpl::Config>,
    }

    fn identity() -> Option<&'static Identity> {
        static ME: OnceLock<Option<Identity>> = OnceLock::new();
        let make = || -> anyhow::Result<Identity> {
            use sha2::Digest;
            let key = rcgen::KeyPair::generate()?;
            let certificate = rcgen::CertificateParams::new(vec!["commos".into()])?.self_signed(&key)?.der().to_vec();
            let hex: Vec<_> = sha2::Sha256::digest(&certificate).iter().map(|b| format!("{b:02X}")).collect();
            Ok(Identity {
                certificate: DtlsCertificate { certificate, private_key: key.serialize_der() },
                fingerprint: hex.join(":"),
                config: Arc::new(
                    dimpl::Config::builder()
                        .with_crypto_provider(dimpl::crypto::rust_crypto::default_provider())
                        // ICE has shown already that they are where they say.
                        .use_server_cookie(false)
                        .build()?,
                ),
            })
        };
        ME.get_or_init(|| make().inspect_err(|e| tracing::error!("browsers cannot be called: {e}")).ok()).as_ref()
    }

    /// One browser's connection.
    pub struct Rtc {
        pub terms: Terms,
        theirs: Option<Fingerprint>,
        /// `None` once it has gone wrong, which cannot be mended.
        dtls: Option<Dtls>,
        /// Whether they turned out to have the certificate they said they would.
        known: bool,
        agreed: bool,
        wake: Option<Instant>,
    }

    impl Rtc {
        /// To answer `offer` or, without one, to make an offer.
        pub fn new(offer: Option<&str>) -> Option<Rtc> {
            let me = identity()?;
            let now = Instant::now();
            let mut dtls = Dtls::new_auto(me.config.clone(), me.certificate.clone(), now);
            dtls.handle_timeout(now).ok()?; // which is how it is started
            let mut rtc = Rtc {
                terms: Terms::new(&me.fingerprint, offer),
                theirs: None,
                dtls: Some(dtls),
                known: false,
                agreed: false,
                wake: None,
            };
            match offer {
                Some(sdp) => rtc.expect(sdp).then_some(rtc),
                None => Some(rtc),
            }
        }

        /// Learn from their description who to expect.
        pub fn expect(&mut self, sdp: &str) -> bool {
            self.theirs = Fingerprint::from_sdp(sdp);
            self.theirs.is_some()
        }

        pub fn check(&mut self, request: &[u8], from: SocketAddr) -> Option<(Vec<u8>, bool)> {
            self.terms.answer_check(request, from)
        }

        /// Take in part of the key exchange, replying with `send`. Returns the keys when it is done.
        pub fn agree(&mut self, packet: &[u8], send: impl FnMut(&[u8])) -> Option<SrtpSession> {
            if let Err(e) = self.dtls.as_mut()?.handle_packet(packet) {
                return self.fail(e);
            }
            self.go_on(send)
        }

        /// Until something should be said again, because there was no reply to it.
        pub async fn due(&self) {
            match self.wake.filter(|_| !self.agreed && self.dtls.is_some()) {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        }

        pub fn again(&mut self, send: impl FnMut(&[u8])) {
            self.wake = None;
            let Some(dtls) = &mut self.dtls else { return };
            match dtls.handle_timeout(Instant::now()) {
                Ok(()) => {
                    self.go_on(send);
                }
                Err(e) => {
                    self.fail(e);
                }
            }
        }

        fn fail(&mut self, why: impl std::fmt::Display) -> Option<SrtpSession> {
            tracing::warn!("no encrypted audio with a browser: {why}");
            self.dtls = None;
            None
        }

        fn go_on(&mut self, mut send: impl FnMut(&[u8])) -> Option<SrtpSession> {
            let mut buf = vec![0u8; 2048];
            let mut keys = None;
            loop {
                match self.dtls.as_mut()?.poll_output(&mut buf) {
                    Output::Packet(p) => send(p),
                    Output::BufferTooSmall { needed } => buf.resize(needed, 0),
                    Output::PeerCert(c) => self.known = self.theirs.as_ref().is_some_and(|f| f.is_of(c)),
                    Output::KeyingMaterial(k, profile) => keys = session(&k, profile),
                    Output::Timeout(t) => {
                        self.wake = Some(t);
                        break;
                    }
                    _ => {}
                }
            }
            let keys = keys?;
            if !self.known {
                return self.fail("it is not who its description said");
            }
            self.agreed = true;
            Some(keys)
        }
    }

    /// The keys, which come as theirs, ours, their salt, our salt: they began the exchange.
    fn session(k: &[u8], profile: SrtpProfile) -> Option<SrtpSession> {
        let (key, salt) = match profile {
            SrtpProfile::AES128_CM_SHA1_80 => (16, 14),
            SrtpProfile::AEAD_AES_128_GCM => (16, 12),
            SrtpProfile::AEAD_AES_256_GCM => (32, 12),
            _ => return None,
        };
        if k.len() < 2 * (key + salt) {
            return None;
        }
        let context = |i: usize| {
            let (key, salt) = (&k[i * key..][..key], &k[2 * key + i * salt..][..salt]);
            Some(match profile {
                SrtpProfile::AES128_CM_SHA1_80 => SrtpContext::new(key.try_into().ok()?, salt.try_into().ok()?),
                _ => SrtpContext::gcm(key, salt.try_into().ok()?),
            })
        };
        Some(SrtpSession { inbound: context(0)?, outbound: context(1)? })
    }
}

/// A browser's check of whether we are there.
#[cfg(test)]
pub(crate) fn check(t: &Terms, user: &str, chosen: bool) -> Vec<u8> {
    let mut m = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
    m.extend_from_slice(&[5; 12]);
    attribute(&mut m, 0x0006, user.as_bytes());
    m.resize(m.len().next_multiple_of(4), 0);
    if chosen {
        attribute(&mut m, 0x0025, &[]);
    }
    set_length(&mut m, 24);
    let mut mac = t.mac();
    mac.update(&m);
    let tag = mac.finalize().into_bytes();
    attribute(&mut m, 0x0008, &tag);
    set_length(&mut m, 8);
    attribute(&mut m, 0x8028, &[0; 4]);
    m
}

/// Enough of a browser to talk to in tests.
#[cfg(all(test, feature = "tls"))]
pub(crate) mod fake {
    use super::*;
    use crate::sip::srtp::{SrtpContext, SrtpSession};
    use dimpl::{Dtls, DtlsCertificate, Output, SrtpProfile};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::net::UdpSocket;
    use tokio::time::Duration;

    pub struct Browser {
        pub sock: UdpSocket,
        dtls: Dtls,
        pub fingerprint: String,
        pub keys: Option<SrtpSession>,
        pub profile: Option<SrtpProfile>,
    }

    impl Browser {
        pub async fn new(newer: bool) -> Browser {
            use sha2::Digest;
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = rcgen::CertificateParams::new(vec![]).unwrap().self_signed(&key).unwrap().der().to_vec();
            let hex: Vec<_> = sha2::Sha256::digest(&cert).iter().map(|b| format!("{b:02X}")).collect();
            let config = dimpl::Config::builder().with_crypto_provider(dimpl::crypto::rust_crypto::default_provider());
            let make = if newer { Dtls::new_13 } else { Dtls::new_12 };
            let cert = DtlsCertificate { certificate: cert, private_key: key.serialize_der() };
            let mut dtls = make(Arc::new(config.build().unwrap()), cert, Instant::now());
            dtls.set_active(true);
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            Browser { sock, dtls, fingerprint: hex.join(":"), keys: None, profile: None }
        }

        pub fn sdp(&self) -> String {
            format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE audio\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111 0 8 110 126\r\nc=IN IP4 0.0.0.0\r\na=mid:audio\r\na=ice-ufrag:b\r\n\
                 a=ice-pwd:browserbrowserbrowserb\r\na=fingerprint:sha-256 {}\r\na=setup:actpass\r\na=rtcp-mux\r\n\
                 a=rtpmap:111 opus/48000/2\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\n\
                 a=rtpmap:110 telephone-event/48000\r\na=rtpmap:126 telephone-event/8000\r\na=sendrecv\r\n",
                self.fingerprint
            )
        }

        /// Do as `theirs` says: check the address, and agree on keys. Gives up after a second.
        pub async fn connect(&mut self, theirs: &str) {
            let find = |k: &str| theirs.lines().find_map(|l| l.strip_prefix(k)).unwrap_or_else(|| panic!("no {k}")).to_string();
            let candidate = find("a=candidate:");
            let c: Vec<_> = candidate.split(' ').collect();
            self.sock.connect(format!("{}:{}", c[4], c[5])).await.unwrap();
            let terms = Terms {
                ufrag: find("a=ice-ufrag:"),
                password: find("a=ice-pwd:"),
                fingerprint: "",
                mid: String::new(),
                offering: false,
            };
            let mut buf = [0u8; 2048];
            self.sock.send(&check(&terms, &format!("{}:b", terms.ufrag), true)).await.unwrap();
            let n = self.sock.recv(&mut buf).await.unwrap();
            assert_eq!(buf[..2], [1, 1]);
            assert!(n > 20);

            self.dtls.handle_timeout(Instant::now()).unwrap();
            let end = tokio::time::Instant::now() + Duration::from_secs(1);
            loop {
                let mut out = [0u8; 2048];
                loop {
                    match self.dtls.poll_output(&mut out) {
                        Output::Packet(p) => {
                            self.sock.send(p).await.unwrap();
                        }
                        Output::KeyingMaterial(k, profile) => {
                            let (key, salt) = match profile {
                                SrtpProfile::AEAD_AES_128_GCM => (16, 12),
                                SrtpProfile::AEAD_AES_256_GCM => (32, 12),
                                p => panic!("{p:?}"),
                            };
                            let context =
                                |i: usize| SrtpContext::gcm(&k[i * key..][..key], k[2 * key + i * salt..][..salt].try_into().unwrap());
                            self.keys = Some(SrtpSession { inbound: context(1), outbound: context(0) });
                            self.profile = Some(profile);
                        }
                        Output::Timeout(_) => break,
                        _ => {}
                    }
                }
                let patience = if self.keys.is_some() { Duration::from_millis(100) } else { Duration::from_secs(1) };
                match tokio::time::timeout_at(end.min(tokio::time::Instant::now() + patience), self.sock.recv(&mut buf)).await {
                    Ok(n) => self.dtls.handle_packet(&buf[..n.unwrap()]).unwrap(),
                    Err(_) => return,
                }
            }
        }

        pub async fn say(&mut self, rtp: &[u8]) {
            let sent = self.keys.as_mut().expect("agreed").outbound.protect(rtp).unwrap();
            self.sock.send(&sent).await.unwrap();
        }

        pub async fn hear(&mut self) -> Vec<u8> {
            let mut buf = [0u8; 2048];
            loop {
                let n = tokio::time::timeout(Duration::from_secs(2), self.sock.recv(&mut buf)).await.expect("audio").unwrap();
                if buf[0] >> 6 == 2 {
                    return self.keys.as_mut().unwrap().inbound.unprotect(&buf[..n]).expect("genuine");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terms() -> Terms {
        Terms { ufrag: "ours".into(), password: "secret".into(), fingerprint: "AB", mid: "0".into(), offering: false }
    }

    #[test]
    fn checks_are_answered_for_those_who_know_the_password() {
        let from: SocketAddr = "192.0.2.1:32853".parse().unwrap();
        let t = terms();
        let (r, chosen) = t.answer_check(&check(&t, "ours:x", true), from).unwrap();
        assert!(chosen && !t.answer_check(&check(&t, "ours:x", false), from).unwrap().1);
        assert_eq!((&r[..2], &r[8..20]), (&[1, 1][..], &[5; 12][..]));
        assert_eq!(usize::from(u16::from_be_bytes([r[2], r[3]])), r.len() - 20);
        // RFC 5769 §2.2 has the same address hidden the same way.
        assert_eq!(r[20..32], [0, 0x20, 0, 8, 0, 1, 0xa1, 0x47, 0xe1, 0x12, 0xa6, 0x43]);

        let other = Terms { password: "guess".into(), ..terms() };
        assert!(t.answer_check(&check(&other, "ours:x", true), from).is_none());
        assert!(t.answer_check(&check(&t, "theirs:x", true), from).is_none());
        let whole = check(&t, "ours:x", true);
        for n in 0..whole.len() {
            assert!(t.answer_check(&whole[..n], from).is_none());
        }
    }

    #[test]
    fn descriptions() {
        assert!(is_browser("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\n"));
        assert!(!is_browser("m=audio 9 RTP/SAVPF 0\r\n") && !is_browser("m=audio 9 RTP/AVP 0\r\n"));
        let f = Fingerprint::from_sdp("a=fingerprint:SHA-256 2C:F2:4D:BA:5F:B0:A3:0E:26:E8:3B:2A:C5:B9:E2:9E:1B:16:1E:5C:1F:A7:42:5E:73:04:33:62:93:8B:98:24\r\n");
        assert!(f.as_ref().unwrap().is_of(b"hello") && !f.unwrap().is_of(b"hullo"));
        assert_eq!(Fingerprint::from_sdp("a=fingerprint:sha-256 zz\r\n"), None);
        let answer = Terms::new("AB", Some("a=mid:audio1\r\n"));
        assert!(answer.lines("10.0.0.1".parse().unwrap(), 4000).contains("a=mid:audio1\r\n"));
        assert!(answer.lines("10.0.0.1".parse().unwrap(), 4000).contains("a=setup:passive\r\n"));
        assert!(Terms::new("AB", None).lines("10.0.0.1".parse().unwrap(), 1).contains("a=setup:actpass\r\n"));
    }
}
