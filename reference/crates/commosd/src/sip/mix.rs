//! Adding people's audio together: conferences, and both sides of a recorded call.
//!
//! Everything here is arithmetic on 20 ms frames of 8 kHz audio, with no I/O.

use std::collections::VecDeque;
use std::sync::OnceLock;

use super::g711::{self, G711};

/// Samples in 20 ms.
pub const FRAME: usize = 160;

const fn table(ulaw: bool) -> [i16; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = if ulaw { g711::ulaw_to_linear(i as u8) } else { g711::alaw_to_linear(i as u8) };
        i += 1;
    }
    t
}
static ULAW: [i16; 256] = table(true);
static ALAW: [i16; 256] = table(false);

fn decoder(codec: G711) -> &'static [i16; 256] {
    match codec {
        G711::Ulaw => &ULAW,
        G711::Alaw => &ALAW,
    }
}

fn clip(x: i32) -> i16 {
    x.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Audio from one person, evened out: it arrives in bursts and leaves a frame at a time.
#[derive(Default)]
pub struct Jitter {
    samples: VecDeque<i16>,
    /// Enough has arrived to start (again).
    flowing: bool,
    last: Option<u16>,
    /// Frames since they were last loud enough to be speaking.
    quiet: u8,
}

/// Waited for before starting, so that packets a little late are still in time.
const CUSHION: usize = 2 * FRAME;
/// More than this waiting means their clock is faster than ours, or the network caught up.
const MOST: usize = 8 * FRAME;
/// Mean level that counts as speaking, and how long after it they are still taken to be. Leaving
/// out everybody who only breathes keeps a big conference quiet.
const LOUD: u32 = 60;
const LINGER: u8 = 25;

impl Jitter {
    pub fn push(&mut self, codec: G711, seq: u16, payload: &[u8]) {
        // Heard already, or overtaken.
        if self.last.is_some_and(|l| (-4..=0).contains(&(seq.wrapping_sub(l) as i16))) {
            return;
        }
        self.last = Some(seq);
        let t = decoder(codec);
        self.samples.extend(payload.iter().map(|&b| t[b as usize]));
        if self.samples.len() > MOST {
            self.samples.drain(..self.samples.len() - CUSHION);
        }
        self.flowing |= self.samples.len() >= CUSHION;
    }

    /// The next frame, if they are speaking.
    pub fn pop(&mut self) -> Option<[i16; FRAME]> {
        if !self.flowing || self.samples.len() < FRAME {
            self.flowing = false;
            self.quiet = LINGER;
            return None;
        }
        let mut frame = [0; FRAME];
        frame.iter_mut().zip(self.samples.drain(..FRAME)).for_each(|(f, s)| *f = s);
        let level = frame.iter().map(|s| s.unsigned_abs() as u32).sum::<u32>() / FRAME as u32;
        self.quiet = if level >= LOUD { 0 } else { self.quiet.saturating_add(1) };
        (self.quiet < LINGER).then_some(frame)
    }
}

/// What a room sounds like for 20 ms.
///
/// Those who are only listening all hear the same, so it is encoded once for them; only those
/// speaking need audio of their own, without themselves in it.
pub struct Frame {
    total: [i32; FRAME],
    speakers: Vec<(u64, [i16; FRAME])>,
    coded: [OnceLock<[u8; FRAME]>; 2],
}

impl Default for Frame {
    fn default() -> Self {
        Frame { total: [0; FRAME], speakers: Vec::new(), coded: Default::default() }
    }
}

impl Frame {
    /// Add somebody's audio.
    pub fn speaks(&mut self, who: u64, audio: [i16; FRAME]) {
        self.sounds(&audio);
        self.speakers.push((who, audio));
    }

    /// Add something that everybody hears.
    pub fn sounds(&mut self, audio: &[i16; FRAME]) {
        self.total.iter_mut().zip(audio).for_each(|(t, s)| *t += *s as i32);
    }

    /// Everything, encoded.
    pub fn all(&self, codec: G711) -> &[u8; FRAME] {
        self.coded[(codec == G711::Alaw) as usize].get_or_init(|| self.total.map(|t| codec.encode(clip(t))))
    }

    /// What `who` hears; `own` is somewhere to put it.
    pub fn heard_by<'a>(&'a self, who: u64, codec: G711, own: &'a mut [u8; FRAME]) -> &'a [u8; FRAME] {
        let Some((_, said)) = self.speakers.iter().find(|(k, _)| *k == who) else { return self.all(codec) };
        for ((o, t), s) in own.iter_mut().zip(&self.total).zip(said) {
            *o = codec.encode(clip(t - *s as i32));
        }
        own
    }
}

/// Decode a stretch of μ-law that is played over and over.
pub fn next_of_loop(ulaw: &[u8], pos: &mut usize) -> [i16; FRAME] {
    let mut frame = [0; FRAME];
    if !ulaw.is_empty() {
        for f in &mut frame {
            *f = ULAW[ulaw[*pos % ulaw.len()] as usize];
            *pos = (*pos + 1) % ulaw.len();
        }
    }
    frame
}

/// Two people's audio as one, for a recording. Nothing keeps time but the audio itself: whatever one
/// says waits for the other's until it is clear that none is coming.
pub struct Pair {
    codec: G711,
    waiting: [VecDeque<u8>; 2],
}

/// How far one side can be behind before it is taken to be silent (200 ms).
const PATIENCE: usize = 1600;

impl Pair {
    pub fn new(codec: G711) -> Self {
        Pair { codec, waiting: Default::default() }
    }

    /// Add what one side (0 or 1) said, and append whatever is ready to `out`.
    pub fn push(&mut self, side: usize, payload: &[u8], out: &mut Vec<u8>) {
        self.waiting[side].extend(payload);
        let t = decoder(self.codec);
        let [a, b] = &mut self.waiting;
        let both = a.len().min(b.len());
        out.extend(a.drain(..both).zip(b.drain(..both)).map(|(a, b)| {
            self.codec.encode(clip(t[a as usize] as i32 + t[b as usize] as i32))
        }));
        let ahead = &mut self.waiting[side];
        let alone = ahead.len().saturating_sub(PATIENCE);
        out.extend(ahead.drain(..alone));
    }

    /// Whatever is left when the call ends.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        self.waiting.iter_mut().for_each(|w| out.extend(w.drain(..)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn say(j: &mut Jitter, level: i16, seqs: std::ops::Range<u16>) {
        seqs.for_each(|s| j.push(G711::Ulaw, s, &[g711::linear_to_ulaw(level); FRAME]));
    }

    #[test]
    fn everybody_hears_the_others_and_not_themselves() {
        let mut f = Frame::default();
        f.speaks(1, [1000; FRAME]);
        f.speaks(2, [500; FRAME]);
        let hears = |who, codec| {
            let mut own = [0; FRAME];
            decoder(codec)[f.heard_by(who, codec, &mut own)[7] as usize] as i32
        };
        for codec in [G711::Ulaw, G711::Alaw] {
            assert!((hears(1, codec) - 500).abs() < 30);
            assert!((hears(2, codec) - 1000).abs() < 50);
            assert!((hears(3, codec) - 1500).abs() < 70);
        }
        // Loud together is not wrapped round.
        let mut f = Frame::default();
        f.speaks(1, [30000; FRAME]);
        f.speaks(2, [30000; FRAME]);
        assert!(ULAW[f.all(G711::Ulaw)[0] as usize] > 30000);
    }

    #[test]
    fn jitter_waits_then_flows_and_stays_short() {
        let mut j = Jitter::default();
        say(&mut j, 1000, 0..1);
        assert!(j.pop().is_none(), "waits for a cushion");
        say(&mut j, 1000, 1..2);
        assert!(j.pop().is_some() && j.pop().is_some() && j.pop().is_none());
        say(&mut j, 1000, 2..40);
        assert!(j.samples.len() <= MOST);
        let before = j.samples.len();
        say(&mut j, 1000, 39..40);
        assert_eq!(j.samples.len(), before, "a repeat");
    }

    #[test]
    fn those_who_say_nothing_are_left_out() {
        let mut j = Jitter::default();
        say(&mut j, 1000, 0..3);
        assert!(j.pop().is_some());
        let mut spoke = 0;
        for s in 3..60 {
            say(&mut j, 5, s..s + 1);
            spoke += j.pop().is_some() as u32;
        }
        assert!((LINGER as u32 - 2..LINGER as u32 + 4).contains(&spoke), "{spoke}");
    }

    #[test]
    fn a_recording_has_both_sides_in_step() {
        let mut p = Pair::new(G711::Ulaw);
        let (a, b) = (g711::linear_to_ulaw(1000), g711::linear_to_ulaw(2000));
        let mut out = Vec::new();
        p.push(0, &[a; 160], &mut out);
        assert!(out.is_empty());
        p.push(1, &[b; 160], &mut out);
        assert_eq!(out.len(), 160);
        assert!((ULAW[out[0] as usize] - 3000).abs() < 130);
        // Only one of them sends anything.
        (0..20).for_each(|_| p.push(0, &[a; 160], &mut out));
        p.finish(&mut out);
        assert_eq!(out.len(), 21 * 160);
        assert_eq!(out[200], a);
    }
}
