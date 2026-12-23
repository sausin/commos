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
    /// Packets heard from this party. Shared with whoever watches for a phone that has gone.
    pub heard: Arc<AtomicU32>,
    /// How well they are heard.
    pub quality: super::quality::Quality,
    /// The keys they press.
    pub keys: super::dtmf::Keys,
    /// Encryption scratch space, reused across packets.
    out: Vec<u8>,
    // The stream CommOS itself originates to this party (prompts, music, ringback). One continuous
    // sequence for the life of the leg: with SRTP a repeated (SSRC, sequence) would reuse keystream.
    ssrc: u32,
    seq: u16,
    ts: u32,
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
            heard: Arc::default(),
            quality: Default::default(),
            keys: Default::default(),
            out: Vec::new(),
            ssrc: u32::from_be_bytes([r[0], r[1], r[2], r[3]]),
            seq: u16::from_be_bytes([r[4], r[5]]) & 0x7fff,
            ts: u32::from(r[6]) << 8 | u32::from(r[7]),
        })
    }

    /// Wait for a packet and return its plaintext length in `buf`, or `None` for one that failed
    /// authentication. Cancel-safe.
    pub async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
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

    /// Send one plaintext RTP packet to this party, encrypting it if the leg is secure. Dropped if
    /// the party has not been heard from yet.
    pub async fn send(&mut self, rtp: &[u8]) {
        let Some(dst) = self.peer else { return };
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
