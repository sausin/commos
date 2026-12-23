//! How well a party's audio reaches us: what is lost on the way, and how unevenly the rest arrives.
//!
//! Fed every packet, so it does no more than a little arithmetic per packet.

use std::time::Instant;

/// Enough to judge by: five seconds of audio.
const ENOUGH: u32 = 250;

#[derive(Default)]
pub struct Quality {
    stream: Option<Stream>,
    /// Totals of streams before this one.
    expected: u32,
    received: u32,
}

struct Stream {
    ssrc: [u8; 4],
    first: u32,
    /// The highest sequence number so far, counting on past 65535.
    highest: u32,
    received: u32,
    started: Instant,
    /// When the last packet arrived less when it was spoken, in samples.
    transit: i64,
    /// RFC 3550 §6.4.1, in samples.
    jitter: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Heard {
    /// Percent.
    pub loss: f64,
    pub jitter_ms: f64,
}

impl Heard {
    /// What a listener would give it out of 5, by the E-model (ITU-T G.107) as simplified for VoIP.
    pub fn mos(&self) -> f64 {
        let delay = 20.0 + 2.0 * self.jitter_ms;
        let late = 0.024 * delay + if delay > 177.3 { 0.11 * (delay - 177.3) } else { 0.0 };
        let r = (93.2 - late - 95.0 * self.loss / (self.loss + 25.1)).clamp(0.0, 100.0);
        (1.0 + 0.035 * r + 7e-6 * r * (r - 60.0) * (100.0 - r)).clamp(1.0, 4.5)
    }

    pub fn worse(self, other: Heard) -> Heard {
        if other.mos() < self.mos() { other } else { self }
    }
}

impl Quality {
    pub fn hear(&mut self, rtp: &[u8]) {
        if rtp.len() < 12 || rtp[0] >> 6 != 2 {
            return;
        }
        let ssrc = [rtp[8], rtp[9], rtp[10], rtp[11]];
        let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        let spoken = u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]) as i64;
        match &mut self.stream {
            Some(s) if s.ssrc == ssrc => {
                let ahead = seq.wrapping_sub(s.highest as u16) as i16;
                if ahead.unsigned_abs() > 3000 {
                    // It has started over: what is missing in between was never sent.
                    let over = Stream { first: seq as u32, highest: seq as u32, received: 0, ..*s };
                    let old = std::mem::replace(s, over);
                    self.expected += old.highest - old.first + 1;
                    self.received += old.received;
                } else if ahead > 0 {
                    s.highest += ahead as u32;
                }
                s.received += 1;
                // Audio with a fixed payload type is all in units of 1/8000 s; keys repeat a timestamp.
                if rtp[1] & 0x7f < 96 {
                    let transit = (s.started.elapsed().as_micros() * 8 / 1000) as i64 - spoken;
                    let moved = (transit - s.transit).unsigned_abs();
                    s.transit = transit;
                    // More than a second is a pause or a jump, not jitter.
                    if moved < 8000 {
                        s.jitter += (moved as f32 - s.jitter) / 16.0;
                    }
                }
            }
            other => {
                if let Some(s) = other.take() {
                    self.expected += s.highest - s.first + 1;
                    self.received += s.received;
                }
                let first = seq as u32;
                let started = Instant::now();
                *other = Some(Stream { ssrc, first, highest: first, received: 1, started, transit: -spoken, jitter: 0.0 });
            }
        }
    }

    /// How it has been, if there has been enough to say.
    pub fn heard(&self) -> Option<Heard> {
        let s = self.stream.as_ref()?;
        let expected = self.expected + (s.highest - s.first + 1);
        let received = self.received + s.received;
        (expected >= ENOUGH).then(|| Heard {
            loss: expected.saturating_sub(received) as f64 * 100.0 / expected as f64,
            jitter_ms: s.jitter as f64 / 8.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u16, ssrc: u8) -> [u8; 172] {
        let mut p = [0u8; 172];
        p[0] = 0x80;
        p[2..4].copy_from_slice(&seq.to_be_bytes());
        p[4..8].copy_from_slice(&(seq as u32 * 160).to_be_bytes());
        p[11] = ssrc;
        p
    }

    #[test]
    fn counts_what_is_missing() {
        let mut q = Quality::default();
        for i in 0..1000u16 {
            if i % 10 != 5 {
                q.hear(&packet(65_000u16.wrapping_add(i), 1)); // past the end of the numbers
            }
        }
        let h = q.heard().unwrap();
        assert!((h.loss - 10.0).abs() < 0.2, "{h:?}");
        assert!(h.mos() < 3.6, "{}", h.mos());
        assert!(Heard { loss: 0.0, jitter_ms: 1.0 }.mos() > 4.3);
        assert_eq!(h.worse(Heard { loss: 0.0, jitter_ms: 1.0 }), h);
    }

    #[test]
    fn a_new_or_restarted_stream_is_not_loss() {
        let mut q = Quality::default();
        assert!(q.heard().is_none());
        (0..200).for_each(|i| q.hear(&packet(i, 1)));
        (0..200).for_each(|i| q.hear(&packet(30_000 + i, 2)));
        (0..200).for_each(|i| q.hear(&packet(i, 2)));
        assert_eq!(q.heard().unwrap().loss, 0.0);
    }
}
