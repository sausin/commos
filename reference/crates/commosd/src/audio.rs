//! The audio formats a call can be stored in, and the WAV header that makes stored audio playable.
//!
//! Audio is stored exactly as it was negotiated, without a header. Wrapping it in WAV on the way
//! out needs no transcoding: WAV carries G.711 and G.722 as they are.

/// How stored audio is encoded. A closed set: SDP codec names come from the remote phone, so they
/// must never reach a file name or a response header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioFormat {
    #[default]
    Ulaw,
    Alaw,
    G722,
    /// A codec CommOS relays but cannot describe (Opus, G.729, …).
    Other,
}

impl AudioFormat {
    /// From an SDP codec name (`PCMU`).
    pub fn from_codec(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "PCMU" => Self::Ulaw,
            "PCMA" => Self::Alaw,
            "G722" => Self::G722,
            _ => Self::Other,
        }
    }

    /// The MIME type it is stored under. `audio/basic` is 8 kHz mono μ-law (RFC 2046).
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Ulaw => "audio/basic",
            Self::Alaw => "audio/pcma",
            Self::G722 => "audio/g722",
            Self::Other => "application/octet-stream",
        }
    }

    pub fn from_content_type(ct: &str) -> Self {
        [Self::Ulaw, Self::Alaw, Self::G722]
            .into_iter()
            .find(|f| f.content_type().eq_ignore_ascii_case(ct))
            .unwrap_or(Self::Other)
    }

    /// Short name used in spool file names.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Ulaw => "ulaw",
            Self::Alaw => "alaw",
            Self::G722 => "g722",
            Self::Other => "other",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        [Self::Ulaw, Self::Alaw, Self::G722, Self::Other].into_iter().find(|f| f.tag() == tag)
    }

    /// The byte that stands for silence.
    pub fn silence(self) -> u8 {
        if self == Self::Alaw { 0xD5 } else { 0xFF }
    }

    /// Playing time of `bytes` of audio, if the format has a fixed rate.
    pub fn duration_ms(self, bytes: u64) -> Option<u64> {
        (self != Self::Other).then_some(bytes / 8) // all three are 64 kbit/s
    }

    /// A mono WAV header for `data_len` bytes of this audio; `None` if WAV cannot carry it.
    pub fn wav_header(self, data_len: u64) -> Option<Vec<u8>> {
        let (tag, rate, bits): (u16, u32, u16) = match self {
            Self::Ulaw => (7, 8000, 8),
            Self::Alaw => (6, 8000, 8),
            Self::G722 => (0x028F, 16000, 4),
            Self::Other => return None,
        };
        let data_len = u32::try_from(data_len).ok()?;
        // "WAVE" + the 18-byte fmt chunk non-PCM formats need + the data chunk.
        let riff_len = data_len.checked_add(4 + (8 + 18) + 8)?;
        let mut w = Vec::with_capacity(46);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&riff_len.to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&18u32.to_le_bytes());
        w.extend_from_slice(&tag.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // channels
        w.extend_from_slice(&rate.to_le_bytes());
        w.extend_from_slice(&8000u32.to_le_bytes()); // bytes per second
        w.extend_from_slice(&1u16.to_le_bytes()); // block align
        w.extend_from_slice(&bits.to_le_bytes());
        w.extend_from_slice(&0u16.to_le_bytes()); // no format extension
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        Some(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_unknown_codecs_are_other() {
        for (codec, f) in
            [("pcmu", AudioFormat::Ulaw), ("PCMA", AudioFormat::Alaw), ("G722", AudioFormat::G722)]
        {
            assert_eq!(AudioFormat::from_codec(codec), f);
            assert_eq!(AudioFormat::from_content_type(f.content_type()), f);
            assert_eq!(AudioFormat::from_tag(f.tag()), Some(f));
        }
        assert_eq!(AudioFormat::from_codec("../../etc"), AudioFormat::Other);
        assert_eq!(AudioFormat::from_content_type("text/html"), AudioFormat::Other);
        assert_eq!(AudioFormat::from_tag("../x"), None);
    }

    #[test]
    fn wav_header_describes_the_audio() {
        let le = |b: &[u8]| b.iter().rev().fold(0u32, |n, &x| n << 8 | x as u32);
        for (f, tag, rate) in
            [(AudioFormat::Ulaw, 7, 8000), (AudioFormat::Alaw, 6, 8000), (AudioFormat::G722, 0x28F, 16000)]
        {
            let h = f.wav_header(16000).unwrap();
            assert_eq!((h.len(), &h[..4], &h[8..16], &h[38..42]), (46, &b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
            assert_eq!((le(&h[4..8]), le(&h[20..22]), le(&h[24..28]), le(&h[42..46])), (16038, tag, rate, 16000));
            assert_eq!(f.duration_ms(16000), Some(2000));
        }
        assert!(AudioFormat::Other.wav_header(1).is_none());
        assert!(AudioFormat::Ulaw.wav_header(u32::MAX as u64).is_none(), "too long for WAV");
    }
}
