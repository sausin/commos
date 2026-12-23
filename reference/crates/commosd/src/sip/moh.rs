//! Music on hold — a looping audio source streamed to a held (or waiting) caller.
//!
//! Loads operator-supplied G.711 μ-law files from `{data_dir}/moh` (the same headerless `.ulaw`
//! format as the IVR/voicemail prompts), and if none are present synthesises a gentle, non-silent
//! tone loop so hold is never dead air.
//!
//! The source is loaded once at startup and shared behind an [`std::sync::Arc`]. A bridge plays it
//! to a held party ([`super::rtp`]); everything else that waits plays it with
//! [`super::ivr::play_loop`].

use std::sync::{Arc, OnceLock};

use super::codec::Codec;
use super::g711::{self, G711};
use super::g722;

/// 20 ms of 8 kHz G.711 = 160 samples/bytes — the frame size the whole media plane uses.
const FRAME_BYTES: usize = 160;
/// Five minutes.
const HD_BYTES: usize = 5 * 60 * 8000;

/// A looping hold-music source. The stored `ulaw` buffer is a whole number of 20 ms frames
/// (padded with silence if needed) and is never empty, so streaming can always cycle it.
#[derive(Clone, Debug)]
pub struct MohSource {
    ulaw: Arc<[u8]>,
    /// The A-law transcode of `ulaw`, built the first time a PCMA leg needs it.
    alaw: OnceLock<Arc<[u8]>>,
    /// The same for HD calls, up to [`HD_BYTES`] of it, once it is ready.
    g722: Arc<OnceLock<Arc<[u8]>>>,
    /// Whether this source was synthesised (no operator files found) — surfaced for logging.
    pub synthesised: bool,
}

impl MohSource {
    /// Load hold music from `dir`: concatenate every `*.ulaw` file (sorted by name for a
    /// deterministic playlist) into one loop. If the directory is missing or empty, fall back
    /// to [`MohSource::synth`] so hold is never silent.
    pub fn load(dir: &str) -> Self {
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ulaw"))
            .collect();
        files.sort();

        let mut ulaw = Vec::new();
        for path in &files {
            if let Ok(bytes) = std::fs::read(path) {
                ulaw.extend_from_slice(&bytes);
            }
        }
        if ulaw.is_empty() {
            return Self::synth();
        }
        Self::from_ulaw(ulaw, false)
    }

    /// Synthesise a gentle, endlessly-loopable hold tune: a slow, low-amplitude arpeggio of
    /// mellow tones with brief gaps, so a caller on hold hears *something* pleasant rather than
    /// dead air. Deterministic (no RNG), a few seconds long.
    pub fn synth() -> Self {
        // A simple major-triad arpeggio (A3, C#4, E4, C#4) at modest amplitude, each note a
        // fifth of a second with a short rest, μ-law encoded — calm and clearly non-silent.
        const AMP: i16 = 6000;
        const NOTE_MS: usize = 220;
        const REST_MS: usize = 60;
        let notes = [220.0_f64, 277.18, 329.63, 277.18];
        let mut ulaw = Vec::new();
        for &f in notes.iter() {
            ulaw.extend_from_slice(&g711::tone(f, NOTE_MS, AMP, G711::Ulaw));
            ulaw.extend_from_slice(&g711::tone(0.0, REST_MS, 0, G711::Ulaw)); // silence gap
        }
        Self::from_ulaw(ulaw, true)
    }

    fn from_ulaw(ulaw: Vec<u8>, synthesised: bool) -> Self {
        Self { ulaw: pad_to_frame(ulaw).into(), alaw: OnceLock::new(), g722: Arc::default(), synthesised }
    }

    /// Prepare the music for HD calls. It can take a second or so on a small computer, so it is done
    /// apart, before anybody needs it.
    pub fn prepare(&self) {
        let (ulaw, to) = (self.ulaw.clone(), self.g722.clone());
        std::thread::spawn(move || to.set(g722::from_ulaw(&ulaw[..ulaw.len().min(HD_BYTES)]).into()));
    }

    /// The loop in whatever a call is in, if we can encode that.
    pub fn for_call(&self, codec: &Codec) -> Option<Arc<[u8]>> {
        match codec.name.as_str() {
            "G722" => self.g722.get().cloned(),
            name => Some(self.for_codec(G711::from_name(name)?)),
        }
    }

    /// The raw μ-law loop (whole 20 ms frames, non-empty).
    #[allow(dead_code)] // accessor for the streaming/injection path + tests
    pub fn ulaw(&self) -> &[u8] {
        &self.ulaw
    }

    /// Duration of one loop in milliseconds.
    pub fn loop_ms(&self) -> usize {
        self.ulaw.len() / FRAME_BYTES * 20
    }

    /// The loop in `codec`, ready to packetise. The audio is shared, not copied: every bridged call
    /// takes one of these, and an operator's hold music can run to megabytes.
    pub fn for_codec(&self, codec: G711) -> Arc<[u8]> {
        match codec {
            G711::Ulaw => self.ulaw.clone(),
            G711::Alaw => self
                .alaw
                .get_or_init(|| g711::transcode_ulaw(&self.ulaw, codec).into())
                .clone(),
        }
    }
}

/// Pad a μ-law buffer up to a whole number of 20 ms frames with μ-law silence, so it always
/// packetises into complete frames. A non-empty buffer stays non-empty.
fn pad_to_frame(mut ulaw: Vec<u8>) -> Vec<u8> {
    let rem = ulaw.len() % FRAME_BYTES;
    if rem != 0 {
        let silence = G711::Ulaw.silence();
        ulaw.resize(ulaw.len() + (FRAME_BYTES - rem), silence);
    }
    if ulaw.is_empty() {
        // Guarantee the non-empty invariant even for an all-empty input.
        ulaw = vec![G711::Ulaw.silence(); FRAME_BYTES];
    }
    ulaw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synth_is_non_silent_and_frame_aligned() {
        let m = MohSource::synth();
        assert!(m.synthesised);
        assert!(!m.ulaw().is_empty());
        assert_eq!(m.ulaw().len() % FRAME_BYTES, 0, "whole frames");
        // Not all silence — at least some samples differ from the μ-law zero level.
        let silence = G711::Ulaw.silence();
        assert!(m.ulaw().iter().any(|&b| b != silence), "synth MoH must be audible");
        assert!(m.loop_ms() >= 500, "a usable loop length");
    }

    #[test]
    fn pad_rounds_up_to_frame_boundary() {
        assert_eq!(pad_to_frame(vec![]).len(), FRAME_BYTES);
        assert_eq!(pad_to_frame(vec![1; 10]).len(), FRAME_BYTES);
        assert_eq!(pad_to_frame(vec![1; FRAME_BYTES]).len(), FRAME_BYTES);
        assert_eq!(pad_to_frame(vec![1; FRAME_BYTES + 1]).len(), FRAME_BYTES * 2);
        // Padding is silence.
        let padded = pad_to_frame(vec![1; 10]);
        assert_eq!(padded[FRAME_BYTES - 1], G711::Ulaw.silence());
    }

    #[test]
    fn for_codec_transcodes_or_passes_through() {
        let m = MohSource::synth();
        // μ-law is a passthrough of the same bytes.
        assert_eq!(&*m.for_codec(G711::Ulaw), m.ulaw());
        // A-law keeps the same length (byte-for-byte transcode).
        assert_eq!(&*m.for_codec(G711::Alaw), g711::transcode_ulaw(m.ulaw(), G711::Alaw));
        // Calls share one buffer per codec rather than each holding a copy.
        for codec in [G711::Ulaw, G711::Alaw] {
            assert!(Arc::ptr_eq(&m.for_codec(codec), &m.for_codec(codec)));
        }
    }

    #[test]
    fn load_missing_dir_falls_back_to_synth() {
        let m = MohSource::load("/nonexistent/commos/moh/dir");
        assert!(m.synthesised);
        assert!(!m.ulaw().is_empty());
    }

    #[test]
    fn load_concatenates_ulaw_files_in_name_order() {
        // Write two throwaway .ulaw files + a non-ulaw file that must be ignored.
        let dir = std::env::temp_dir().join(format!("commos-moh-test-{}", commos_core::common::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("b.ulaw"), vec![0x22; FRAME_BYTES]).unwrap();
        std::fs::write(dir.join("a.ulaw"), vec![0x11; FRAME_BYTES]).unwrap();
        std::fs::write(dir.join("notes.txt"), b"ignore me").unwrap();

        let m = MohSource::load(dir.to_str().unwrap());
        assert!(!m.synthesised, "operator files present");
        // Sorted: a.ulaw (0x11) then b.ulaw (0x22).
        assert_eq!(m.ulaw().len(), FRAME_BYTES * 2);
        assert_eq!(m.ulaw()[0], 0x11);
        assert_eq!(m.ulaw()[FRAME_BYTES], 0x22);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn short_file_is_padded_to_a_frame() {
        let dir = std::env::temp_dir().join(format!("commos-moh-pad-{}", commos_core::common::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.ulaw"), vec![0x33; 40]).unwrap(); // less than a frame
        let m = MohSource::load(dir.to_str().unwrap());
        assert_eq!(m.ulaw().len(), FRAME_BYTES);
        std::fs::remove_dir_all(&dir).ok();
    }
}
