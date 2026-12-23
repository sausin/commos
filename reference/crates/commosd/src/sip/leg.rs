//! One party's audio: an RTP socket, where that party's audio comes from, and its SRTP keys.
//!
//! A [`LegMedia`] outlives whatever is using it. The same leg can be bridged to a phone, moved to an
//! IVR menu, parked with hold music and bridged to somebody else, without the party's phone being
//! told anything: its RTP keeps going to the same port. That is what makes transfer, park, queues
//! and conferences different uses of one thing.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use tokio::net::UdpSocket;

use super::srtp::SrtpSession;
use super::webrtc::Rtc;

/// Largest RTP datagram handled (audio packets are a few hundred bytes).
pub const MAX_RTP: usize = 2048;

pub struct LegMedia {
    sock: Arc<UdpSocket>,
    /// The local RTP port, as advertised to this party.
    pub port: u16,
    /// Where this party's audio comes from, and so where to send theirs. Learned from the first
    /// packet (symmetric RTP), which works through NAT where the advertised address does not.
    pub peer: Option<SocketAddr>,
    pub srtp: Option<SrtpSession>,
    /// If the party is in a browser, what it takes to get audio to and from there. Until that is
    /// done, `srtp` is not set and nothing is sent.
    pub rtc: Option<Box<Rtc>>,
    /// Packets heard from this party. Shared with whoever watches for a phone that has gone.
    pub heard: Arc<AtomicU32>,
    /// How well they are heard.
    pub quality: super::quality::Quality,
    /// The keys they press.
    pub keys: super::dtmf::Keys,
    /// Makes one stream of all that a browser is sent.
    joined: Joined,
    /// Encryption scratch space, reused across packets.
    out: Vec<u8>,
    // The stream CommOS itself originates to this party (prompts, music, ringback). One continuous
    // sequence for the life of the leg: with SRTP a repeated (SSRC, sequence) would reuse keystream.
    ssrc: u32,
    seq: u16,
    ts: u32,
}

/// What a party hears comes from different places in turn: another party, hold music, whoever the
/// call is transferred to. To a phone each is a new stream, which it takes to at once. A browser does
/// not always (going back to an earlier one leaves it silent), so it gets a single one that never
/// breaks off.
#[derive(Default)]
struct Joined {
    /// Whose packets are being sent now.
    from: Option<[u8; 4]>,
    /// What to add to their numbers and times.
    seq_by: u16,
    ts_by: u32,
    /// The furthest that has been sent, and when.
    seq: u16,
    ts: u32,
    at: Option<tokio::time::Instant>,
}

impl Joined {
    fn renumber(&mut self, rtp: &mut [u8], ssrc: u32, now: tokio::time::Instant) {
        let from = [rtp[8], rtp[9], rtp[10], rtp[11]];
        let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        let ts = u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]);
        if self.from != Some(from) {
            if let Some(at) = self.at {
                let passed = (now - at).as_millis().max(20) as u32 * 8;
                self.seq_by = self.seq.wrapping_add(1).wrapping_sub(seq);
                self.ts_by = self.ts.wrapping_add(passed).wrapping_sub(ts);
                rtp[1] |= 0x80; // the start of something new
            }
            self.from = Some(from);
        }
        let (seq, ts) = (seq.wrapping_add(self.seq_by), ts.wrapping_add(self.ts_by));
        if self.at.is_none() || (seq.wrapping_sub(self.seq) as i16) > 0 {
            (self.seq, self.ts, self.at) = (seq, ts, Some(now));
        }
        rtp[2..4].copy_from_slice(&seq.to_be_bytes());
        rtp[4..8].copy_from_slice(&ts.to_be_bytes());
        rtp[8..12].copy_from_slice(&ssrc.to_be_bytes());
    }
}

impl LegMedia {
    pub async fn bind() -> std::io::Result<Self> {
        Self::from_socket(UdpSocket::bind("0.0.0.0:0").await?)
    }

    pub fn from_socket(sock: UdpSocket) -> std::io::Result<Self> {
        let mut r = [0u8; 8];
        getrandom::getrandom(&mut r).map_err(std::io::Error::other)?;
        Ok(LegMedia {
            port: sock.local_addr()?.port(),
            sock: Arc::new(sock),
            peer: None,
            srtp: None,
            rtc: None,
            heard: Arc::default(),
            quality: Default::default(),
            keys: Default::default(),
            joined: Joined::default(),
            out: Vec::new(),
            ssrc: u32::from_be_bytes([r[0], r[1], r[2], r[3]]),
            seq: u16::from_be_bytes([r[4], r[5]]) & 0x7fff,
            ts: u32::from(r[6]) << 8 | u32::from(r[7]),
        })
    }

    /// Wait for a packet and return its plaintext length in `buf`, or `None` for one that failed
    /// authentication or was not audio. Cancel-safe.
    pub async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        if self.rtc.is_some() {
            return self.recv_from_browser(buf).await;
        }
        let (n, from) = self.sock.recv_from(buf).await?;
        let n = match &mut self.srtp {
            Some(s) => match s.inbound.unprotect_in_place(&mut buf[..n]) {
                Some(n) => n,
                None => {
                    // Still a hint of where they are if nothing better is known, so the first side
                    // to speak is heard.
                    self.peer.get_or_insert(from);
                    return Ok(None);
                }
            },
            None => n,
        };
        if self.peer != Some(from) {
            self.peer = Some(from);
        }
        self.heard.fetch_add(1, Ordering::Relaxed);
        self.quality.hear(&buf[..n]);
        Ok(Some(n))
    }

    async fn recv_from_browser(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
        let (sock, Some(rtc)) = (&self.sock, &mut self.rtc) else { return Ok(None) };
        // Whatever is lost here is sent again by one side or the other.
        let reply = |to: Option<SocketAddr>| {
            move |packet: &[u8]| {
                if let Some(to) = to {
                    let _ = sock.try_send_to(packet, to);
                }
            }
        };
        let (n, from) = tokio::select! {
            r = sock.recv_from(buf) => r?,
            _ = rtc.due() => {
                rtc.again(reply(self.peer));
                return Ok(None);
            }
        };
        match buf[0] {
            0..=3 => {
                if let Some((answer, chosen)) = rtc.check(&buf[..n], from) {
                    if chosen || self.peer.is_none() {
                        self.peer = Some(from);
                    }
                    reply(Some(from))(&answer);
                }
            }
            20..=63 if self.peer == Some(from) => {
                if let Some(keys) = rtc.agree(&buf[..n], reply(self.peer)) {
                    self.srtp = Some(keys);
                }
            }
            // Audio, and not the reports about it that come the same way.
            128..=191 if n >= 12 && !(64..96).contains(&(buf[1] & 0x7f)) => {
                let Some(n) = self.srtp.as_mut().and_then(|s| s.inbound.unprotect_in_place(&mut buf[..n])) else {
                    return Ok(None);
                };
                self.heard.fetch_add(1, Ordering::Relaxed);
                self.quality.hear(&buf[..n]);
                return Ok(Some(n));
            }
            _ => {}
        }
        Ok(None)
    }

    /// Send one plaintext RTP packet to this party, encrypting it if the leg is secure. Dropped if
    /// the party has not been heard from yet.
    pub async fn send(&mut self, rtp: &[u8]) {
        let Some(dst) = self.peer else { return };
        let mut one = [0u8; MAX_RTP];
        let rtp = match self.rtc {
            None => rtp,
            Some(_) if self.srtp.is_none() || !(12..=one.len()).contains(&rtp.len()) => return,
            Some(_) => {
                one[..rtp.len()].copy_from_slice(rtp);
                self.joined.renumber(&mut one[..rtp.len()], self.ssrc, tokio::time::Instant::now());
                &one[..rtp.len()]
            }
        };
        let wire = match &mut self.srtp {
            Some(s) => {
                if !s.outbound.protect_into(rtp, &mut self.out) {
                    return;
                }
                &self.out[..]
            }
            None => rtp,
        };
        let _ = self.sock.send_to(wire, dst).await;
    }

    /// Send one frame of audio CommOS generates, continuing this leg's own RTP stream. `first`
    /// marks the start of a stretch of audio.
    pub async fn send_audio(&mut self, pt: u8, payload: &[u8], first: bool) {
        let mut pkt = [0u8; MAX_RTP];
        let n = 12 + payload.len();
        if n > pkt.len() {
            return;
        }
        pkt[0] = 0x80;
        pkt[1] = if first { 0x80 } else { 0 } | (pt & 0x7f);
        pkt[2..4].copy_from_slice(&self.seq.to_be_bytes());
        pkt[4..8].copy_from_slice(&self.ts.to_be_bytes());
        pkt[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        pkt[12..n].copy_from_slice(payload);
        self.seq = self.seq.wrapping_add(1);
        self.ts = self.ts.wrapping_add(payload.len() as u32);
        self.send(&pkt[..n]).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, Instant};

    #[test]
    fn a_browser_hears_one_stream() {
        let (mut j, start) = (Joined::default(), Instant::now());
        let mut send = |ssrc: u8, seq: u16, ts: u32, ms: u64| {
            let mut p = [0x80, 0, 0, 0, 0, 0, 0, 0, ssrc, ssrc, ssrc, ssrc];
            p[2..4].copy_from_slice(&seq.to_be_bytes());
            p[4..8].copy_from_slice(&ts.to_be_bytes());
            j.renumber(&mut p, 7, start + Duration::from_millis(ms));
            assert_eq!(p[8..], [0, 0, 0, 7]);
            (u16::from_be_bytes([p[2], p[3]]), u32::from_be_bytes([p[4], p[5], p[6], p[7]]), p[1] & 0x80 != 0)
        };
        assert_eq!(send(1, 65535, 1000, 0), (65535, 1000, false));
        assert_eq!(send(1, 0, 1160, 20), (0, 1160, false));
        // Somebody else, half a second later.
        assert_eq!(send(2, 500, 90000, 520), (1, 5160, true));
        assert_eq!(send(2, 502, 90320, 560), (3, 5480, false));
        assert_eq!(send(2, 501, 90160, 561), (2, 5320, false)); // late, and still in its place
        // And back.
        assert_eq!(send(1, 30, 6000, 580), (4, 5640, true));
    }

    #[cfg(feature = "tls")]
    #[tokio::test]
    async fn a_browser_is_heard_once_it_is_known() {
        use crate::sip::webrtc::fake::Browser;
        let rtp = |ssrc: u8, seq: u8| [&[0x80, 0, 0, seq, 0, 0, 0, 0, ssrc, 0, 0, 0][..], &[0x42; 160]].concat();
        for newer in [false, true] {
            for honest in [true, false] {
                let mut browser = Browser::new(newer).await;
                let offer = match honest {
                    true => browser.sdp(),
                    false => Browser::new(newer).await.sdp(), // somebody else's fingerprint
                };
                let mut leg = LegMedia::bind().await.unwrap();
                let rtc = Rtc::new(Some(&offer)).unwrap();
                let sdp = rtc.terms.lines("127.0.0.1".parse().unwrap(), leg.port);
                leg.rtc = Some(Box::new(rtc));
                let mut buf = [0u8; MAX_RTP];
                tokio::select! {
                    _ = browser.connect(&sdp) => {}
                    _ = async { loop { assert_eq!(leg.recv(&mut buf).await.unwrap(), None) } } => {}
                }
                assert_eq!(leg.srtp.is_some(), honest, "newer: {newer}");
                if !honest {
                    // Nor is anything sent that others could listen to.
                    leg.send(&rtp(1, 1)).await;
                    while let Ok(n) = browser.sock.try_recv(&mut buf) {
                        assert!(n < 100 || buf[0] < 128);
                    }
                    continue;
                }
                browser.say(&rtp(9, 1)).await;
                assert_eq!(leg.recv(&mut buf).await.unwrap(), Some(172));
                assert_eq!(buf[..172], rtp(9, 1));
                leg.send(&rtp(1, 1)).await;
                leg.send(&rtp(2, 77)).await;
                let (a, b) = (browser.hear().await, browser.hear().await);
                assert_eq!((&a[8..12], a[3] + 1), (&b[8..12], b[3]), "one stream");
                assert_eq!(b[12..], [0x42; 160]);
            }
        }
    }
}
