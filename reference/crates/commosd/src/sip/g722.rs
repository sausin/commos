//! Encoding what we play (hold music, ringing) for calls in G.722, the "HD voice" codec of desk phones
//! and browsers.
//!
//! G.722 sends the lower and the upper half of the sound separately. All that we have to play is
//! 8 kHz G.711, which has no upper half: so only the lower one's encoder is needed, and the upper one
//! is always sent as silence. Audio between two parties is passed on as it is and never comes here.

use super::g711;

/// The two bits that mean silence in the upper half.
const UPPER: u8 = 0xc0;

/// 8 kHz μ-law as G.722 at 64 kbit/s, a byte for a byte.
pub fn from_ulaw(ulaw: &[u8]) -> Vec<u8> {
    let mut lower = Lower::default();
    ulaw.iter().map(|&b| UPPER | lower.encode(i32::from(g711::ulaw_to_linear(b)) >> 1)).collect()
}

const Q6: [i32; 30] = [
    0, 35, 72, 110, 150, 190, 233, 276, 323, 370, 422, 473, 530, 587, 650, 714, 786, 858, 940, 1023, 1121, 1219, 1339,
    1458, 1612, 1765, 1980, 2195, 2557, 2919,
];
/// What the inverse quantiser makes of a code's upper four bits.
const QM4: [i32; 16] =
    [0, -20456, -12896, -8968, -6288, -4240, -2584, -1200, 20456, 12896, 8968, 6288, 4240, 2584, 1200, 0];
const RL42: [usize; 16] = [0, 7, 6, 5, 4, 3, 2, 1, 7, 6, 5, 4, 3, 2, 1, 0];
const WL: [i32; 8] = [-60, -30, 58, 172, 334, 538, 1198, 3042];
const ILB: [i32; 32] = [
    2048, 2093, 2139, 2186, 2233, 2282, 2332, 2383, 2435, 2489, 2543, 2599, 2656, 2714, 2774, 2834, 2896, 2960, 3025,
    3091, 3158, 3228, 3298, 3371, 3444, 3520, 3597, 3676, 3756, 3838, 3922, 4008,
];

/// The lower half's encoder (ITU-T G.722 §3): it sends how far the sound is from what was expected,
/// in steps that grow and shrink with it. The names are the standard's.
struct Lower {
    s: i32,
    sp: i32,
    sz: i32,
    r: [i32; 3],
    a: [i32; 3],
    p: [i32; 3],
    d: [i32; 7],
    b: [i32; 7],
    nb: i32,
    det: i32,
}

impl Default for Lower {
    fn default() -> Self {
        Lower { s: 0, sp: 0, sz: 0, r: [0; 3], a: [0; 3], p: [0; 3], d: [0; 7], b: [0; 7], nb: 0, det: 32 }
    }
}

fn sat(x: i32) -> i32 {
    x.clamp(-32768, 32767)
}

impl Lower {
    fn encode(&mut self, x: i32) -> u8 {
        let e = sat(x - self.s);
        let size = if e >= 0 { e } else { -(e + 1) };
        let i = (1..30).find(|&i| size < (Q6[i] * self.det) >> 12).unwrap_or(30) as i32;
        let code = match (e < 0, i) {
            (true, 1 | 2) => 64 - i,
            (true, _) => 34 - i,
            (false, _) => 62 - i,
        };
        let short = (code >> 2) as usize;
        let d = (self.det * QM4[short]) >> 15;
        self.nb = (((self.nb * 127) >> 7) + WL[RL42[short]]).clamp(0, 18432);
        let (step, shift) = (ILB[((self.nb >> 6) & 31) as usize], 8 - (self.nb >> 11));
        self.det = (if shift < 0 { step << -shift } else { step >> shift }) << 2;
        self.expect_after(d);
        code as u8
    }

    /// Work out what to expect next, now that `d` more than expected has come.
    fn expect_after(&mut self, d: i32) {
        let same = |a: i32, b: i32| (a < 0) == (b < 0);
        self.d[0] = d;
        self.r[0] = sat(self.s + d);
        self.p[0] = sat(self.sz + d);
        let p = self.p;

        let w = sat(self.a[1] << 2);
        let w = if same(p[0], p[1]) { -w } else { w }.min(32767);
        let a2 = (w >> 7) + if same(p[0], p[2]) { 128 } else { -128 } + ((self.a[2] * 32512) >> 15);
        let a2 = a2.clamp(-12288, 12288);
        let most = sat(15360 - a2);
        let a1 = sat(if same(p[0], p[1]) { 192 } else { -192 } + ((self.a[1] * 32640) >> 15)).clamp(-most, most);

        let step = if d == 0 { 0 } else { 128 };
        for i in 1..7 {
            let w = if same(self.d[i], d) { step } else { -step };
            self.b[i] = sat(w + ((self.b[i] * 32640) >> 15));
        }
        self.d.copy_within(0..6, 1);
        self.r.copy_within(0..2, 1);
        self.p.copy_within(0..2, 1);
        self.a = [0, a1, a2];

        self.sp = sat((1..3).map(|i| (self.a[i] * sat(2 * self.r[i])) >> 15).sum());
        self.sz = sat((1..7).map(|i| (self.b[i] * sat(2 * self.d[i])) >> 15).sum());
        self.s = sat(self.sp + self.sz);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sip::g711::G711;

    /// The encoder follows along what the other end will hear, so that can be compared.
    #[test]
    fn what_is_heard_is_what_was_played() {
        for f in [220.0, 1000.0, 3000.0] {
            let tone = g711::tone(f, 200, 8000, G711::Ulaw);
            let (mut lower, mut signal, mut noise) = (Lower::default(), 0.0, 0.0);
            for (i, &b) in tone.iter().enumerate() {
                let x = i32::from(g711::ulaw_to_linear(b)) >> 1;
                lower.encode(x);
                if i > 200 {
                    signal += f64::from(x * x);
                    noise += f64::from(x - lower.r[1]).powi(2);
                }
            }
            let snr = 10.0 * (signal / noise).log10();
            assert!(snr > 15.0, "{f} Hz: {snr:.1} dB");
        }
    }

    #[test]
    fn a_byte_for_a_byte_and_silence_is_silent() {
        let quiet = from_ulaw(&[0xff; 320]);
        assert_eq!(quiet.len(), 320);
        assert!(quiet.iter().all(|b| b & 0xc0 == 0xc0));
        let mut lower = Lower::default();
        for i in 0..320 {
            lower.encode(0);
            assert!(i < 20 || lower.r[1].abs() <= 2, "{}", lower.r[1]);
        }
    }
}
