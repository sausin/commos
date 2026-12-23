//! IVR media session (Volume 7) — the "menu/prompt runtime": play a prompt over RTP, collect
//! a DTMF digit, and resolve it to a destination.
//!
//! This is the media-plane execution of an [`Ivr`](commos_core::entities::ivr::Ivr) node.
//! [`run_ivr`] owns a UDP RTP socket: it latches onto the caller (symmetric RTP), streams the
//! prompt as PCMU frames ([`g711`]/20 ms), and concurrently decodes DTMF from the inbound
//! stream — both RFC 4733 telephone-events ([`dtmf`]) and out-of-band SIP INFO digits injected
//! on a channel. Barge-in is supported (a digit pressed during the prompt returns immediately).
//! On an unmatched digit or timeout it applies the node's `invalid_action` (repeat/hangup/route)
//! up to a small attempt cap.

use std::collections::HashMap;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Duration, Instant};

use super::dtmf::{decode_telephone_event, rtp_payload_type, DtmfCollector};
use super::g711::{self, G711};
use super::leg::{LegMedia, MAX_RTP};

/// One PCMU RTP frame is 20 ms == 160 μ-law bytes at 8 kHz.
const FRAME_BYTES: usize = 160;
const FRAME_INTERVAL: Duration = Duration::from_millis(20);
/// Default attempt cap for a `repeat` invalid_action, so a wrong-key loop always terminates.
const DEFAULT_MAX_ATTEMPTS: u32 = 3;
/// Fixed RTP header length (no CSRC/extension — the common case for G.711 desk phones).
const RTP_HEADER_LEN: usize = 12;

/// What an IVR node needs to run: the prompt audio, the DTMF payload type, the digit→
/// destination map, and the timeout / invalid-input behaviour.
pub struct IvrConfig {
    /// Prompt audio (G.711 in `codec`) — a recorded prompt Object, or a synthesised tone.
    pub prompt: Vec<u8>,
    /// The negotiated G.711 codec (PCMU/PCMA) — the RTP payload type prompt frames use.
    pub codec: crate::sip::g711::G711,
    /// The negotiated `telephone-event` RTP payload type (from the SDP answer).
    pub te_pt: u8,
    /// `digit → destination_ref` (e.g. `'1' → "voicemail"`).
    pub options: HashMap<char, String>,
    /// Digit-collection window per attempt.
    pub timeout: Duration,
    /// What to do on an unmatched digit / no input: `repeat`, `hangup`, or a `destination_ref`.
    pub invalid_action: String,
    /// Max prompt+collect attempts before giving up (bounds a `repeat` loop).
    pub max_attempts: u32,
}

impl IvrConfig {
    /// Build a config from an [`Ivr`](commos_core::entities::ivr::Ivr)'s wire fields: the
    /// `options` object (`digit → destination_ref`), `timeout_ms` (default 5 s), and
    /// `invalid_action` (default `repeat`). `prompt`, `codec`, and `te_pt` come from the media
    /// layer (the negotiated codec and DTMF payload type).
    pub fn from_ivr(
        prompt: Vec<u8>,
        codec: crate::sip::g711::G711,
        te_pt: u8,
        options: &serde_json::Value,
        timeout_ms: Option<i64>,
        invalid_action: Option<&str>,
    ) -> Self {
        let mut map = HashMap::new();
        if let Some(obj) = options.as_object() {
            for (k, v) in obj {
                if let (Some(digit), Some(dest)) = (k.chars().next(), v.as_str()) {
                    if k.chars().count() == 1 {
                        map.insert(digit, dest.to_string());
                    }
                }
            }
        }
        let timeout = Duration::from_millis(timeout_ms.filter(|&t| t > 0).unwrap_or(5000) as u64);
        IvrConfig {
            prompt,
            codec,
            te_pt,
            options: map,
            timeout,
            invalid_action: invalid_action.unwrap_or("repeat").to_string(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }
}

/// The result of running an IVR node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IvrOutcome {
    /// A digit matched an option (or `invalid_action` named a destination): route the caller.
    Selected { digit: char, destination: String },
    /// The caller pressed nothing within the window (and `invalid_action` was not a route).
    Timeout,
    /// The caller pressed unmatched digits and `invalid_action` resolved to hangup.
    Invalid,
}

/// Run the IVR menu on `leg`: play the prompt, collect a digit, and resolve it — repeating on
/// invalid input per `invalid_action` up to `max_attempts`. Injected SIP INFO digits arrive on
/// `info_rx`.
pub async fn run_ivr(
    leg: &mut LegMedia,
    cfg: &IvrConfig,
    info_rx: &mut UnboundedReceiver<char>,
) -> IvrOutcome {
    let pt = cfg.codec.payload_type();
    for _ in 0..cfg.max_attempts.max(1) {
        let pressed =
            play_and_collect(leg, &cfg.prompt, pt, cfg.te_pt, cfg.timeout, info_rx).await;
        let matched = pressed.and_then(|d| cfg.options.get(&d).map(|dest| (d, dest)));
        if let Some((digit, dest)) = matched {
            return IvrOutcome::Selected { digit, destination: dest.clone() };
        }
        match (cfg.invalid_action.as_str(), pressed) {
            ("repeat", _) => continue,
            (_, None) => return IvrOutcome::Timeout,
            ("hangup", Some(_)) => return IvrOutcome::Invalid,
            (dest, Some(digit)) => {
                return IvrOutcome::Selected { digit, destination: dest.to_string() }
            }
        }
    }
    IvrOutcome::Timeout
}

/// Stream `prompt` while decoding DTMF, and return the first digit pressed (in-band or injected),
/// or `None` if there is none within `timeout` of the prompt **ending**. Pressing a digit cuts the
/// prompt short.
pub async fn play_and_collect(
    leg: &mut LegMedia,
    prompt: &[u8],
    audio_pt: u8,
    te_pt: u8,
    timeout: Duration,
    info_rx: &mut UnboundedReceiver<char>,
) -> Option<char> {
    let mut frames = prompt.chunks(FRAME_BYTES);
    let mut first = true;
    let mut collector = DtmfCollector::new();
    let mut buf = [0u8; MAX_RTP];
    let mut ticker = tokio::time::interval(FRAME_INTERVAL);
    // A caller who sends no audio at all is never heard from, so the prompt never starts; bound that
    // case by the same total time.
    let length = FRAME_INTERVAL * frames.len() as u32;
    let deadline = tokio::time::sleep_until(Instant::now() + length + timeout);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => return None,
            Some(d) = info_rx.recv() => return Some(d),
            r = leg.recv(&mut buf) => {
                if let Ok(Some(n)) = r {
                    if let Some(d) = decode_telephone_event(&buf[..n], te_pt).and_then(|ev| collector.push(ev)) {
                        return Some(d);
                    }
                }
            }
            _ = ticker.tick(), if frames.len() > 0 => {
                if leg.peer.is_some() {
                    if let Some(f) = frames.next() {
                        leg.send_audio(audio_pt, f, first).await;
                        first = false;
                    }
                }
            }
        }
    }
}

/// Play `audio` (G.711 at payload type `pt`) at 20 ms cadence, returning once it is all sent. What
/// the party says meanwhile is read and dropped, so it does not pile up for whoever reads next.
pub async fn play(leg: &mut LegMedia, pt: u8, audio: &[u8]) {
    let mut ticker = tokio::time::interval(FRAME_INTERVAL);
    let mut buf = [0u8; MAX_RTP];
    let mut frames = audio.chunks(FRAME_BYTES);
    let mut first = true;
    while frames.len() > 0 {
        tokio::select! {
            _ = ticker.tick() => {
                if let Some(f) = frames.next() {
                    leg.send_audio(pt, f, first).await;
                    first = false;
                }
            }
            r = leg.recv(&mut buf) => if r.is_err() { return },
        }
    }
}

/// Play `audio` over and over, for ringback and hold music. Never returns; race it against
/// whatever ends the wait. `pos` is where in the loop to continue from, so music resumes where it
/// left off.
pub async fn play_loop(leg: &mut LegMedia, pt: u8, audio: &[u8], pos: &mut usize) {
    let mut ticker = tokio::time::interval(FRAME_INTERVAL);
    let mut buf = [0u8; MAX_RTP];
    let mut first = true;
    loop {
        tokio::select! {
            _ = ticker.tick(), if !audio.is_empty() => {
                if *pos >= audio.len() {
                    *pos = 0;
                }
                let end = (*pos + FRAME_BYTES).min(audio.len());
                leg.send_audio(pt, &audio[*pos..end], first).await;
                *pos = end;
                first = false;
            }
            r = leg.recv(&mut buf) => if r.is_err() { std::future::pending::<()>().await },
        }
    }
}

/// Append the party's audio to `into` until `max` has elapsed, as μ-law whatever the leg's codec
/// is: μ-law is what stored voicemail is. The caller ends it sooner by dropping the future, and
/// keeps what was captured.
pub async fn record(leg: &mut LegMedia, codec: G711, te_pt: u8, into: &mut Vec<u8>, max: Duration) {
    let mut buf = [0u8; MAX_RTP];
    let deadline = tokio::time::sleep_until(Instant::now() + max);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return,
            r = leg.recv(&mut buf) => match r {
                Ok(Some(n)) if n > RTP_HEADER_LEN && rtp_payload_type(&buf[..n]) != Some(te_pt) => {
                    let audio = &buf[RTP_HEADER_LEN..n];
                    match codec {
                        G711::Ulaw => into.extend_from_slice(audio),
                        G711::Alaw => into.extend(audio.iter().map(|&b| g711::alaw_to_ulaw(b))),
                    }
                }
                Ok(_) => {}
                Err(_) => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sip::dtmf::TELEPHONE_EVENT_PT;
    use std::net::SocketAddr;
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;

    /// A telephone-event RTP packet for `event`, at the negotiated payload type.
    fn te_packet(event: u8, end: bool) -> Vec<u8> {
        let mut p = vec![0x80u8, TELEPHONE_EVENT_PT & 0x7f, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        p.extend_from_slice(&[event, if end { 0x80 } else { 0 }, 0, 160]);
        p
    }

    fn cfg(options: &[(char, &str)], invalid: &str) -> IvrConfig {
        let codec = crate::sip::g711::G711::Ulaw;
        IvrConfig {
            prompt: crate::sip::g711::beep(60, codec), // short prompt so tests are fast
            codec,
            te_pt: TELEPHONE_EVENT_PT,
            options: options.iter().map(|(d, r)| (*d, r.to_string())).collect(),
            timeout: Duration::from_millis(600),
            invalid_action: invalid.to_string(),
            max_attempts: 2,
        }
    }

    #[tokio::test]
    async fn plays_prompt_and_collects_matched_digit() {
        let mut server = LegMedia::bind().await.unwrap();
        let port = server.port;
        let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let config = cfg(&[('1', "voicemail"), ('2', "queue:sales")], "repeat");
        let (_tx, mut rx) = mpsc::unbounded_channel::<char>();

        // Drive the IVR on the server socket.
        let handle = tokio::spawn(async move { run_ivr(&mut server, &config, &mut rx).await });

        // Latch the session, then press "1".
        phone.send_to(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF], srv_addr).await.unwrap();
        // Give the session a moment, then confirm we receive prompt audio (playout).
        let mut buf = [0u8; 2048];
        let got_audio = tokio::time::timeout(Duration::from_millis(200), phone.recv_from(&mut buf))
            .await
            .is_ok();
        assert!(got_audio, "caller should receive prompt RTP frames");
        // Press "1": a burst ending with the End bit.
        for end in [false, true] {
            phone.send_to(&te_packet(1, end), srv_addr).await.unwrap();
        }

        let outcome = handle.await.unwrap();
        assert_eq!(
            outcome,
            IvrOutcome::Selected { digit: '1', destination: "voicemail".into() }
        );
    }

    #[tokio::test]
    async fn injected_info_digit_is_collected() {
        let mut server = LegMedia::bind().await.unwrap();
        let config = cfg(&[('9', "hangup")], "hangup");
        let (tx, mut rx) = mpsc::unbounded_channel::<char>();
        tx.send('9').unwrap(); // SIP INFO digit arrives immediately
        let outcome = run_ivr(&mut server, &config, &mut rx).await;
        assert_eq!(outcome, IvrOutcome::Selected { digit: '9', destination: "hangup".into() });
    }

    #[tokio::test]
    async fn no_input_with_hangup_action_times_out() {
        let mut server = LegMedia::bind().await.unwrap();
        let config = cfg(&[('1', "voicemail")], "hangup"); // no repeat → single attempt
        let (_tx, mut rx) = mpsc::unbounded_channel::<char>();
        // No caller, no digit → the collection window expires.
        let outcome = run_ivr(&mut server, &config, &mut rx).await;
        assert_eq!(outcome, IvrOutcome::Timeout);
    }

    #[test]
    fn from_ivr_parses_options_and_defaults() {
        let opts = serde_json::json!({"1": "voicemail", "2": "queue:sales", "invalid": "x"});
        let cfg = IvrConfig::from_ivr(vec![], crate::sip::g711::G711::Ulaw, TELEPHONE_EVENT_PT, &opts, None, None);
        assert_eq!(cfg.options.get(&'1').map(String::as_str), Some("voicemail"));
        assert_eq!(cfg.options.get(&'2').map(String::as_str), Some("queue:sales"));
        // Multi-char keys are ignored (not single digits).
        assert!(!cfg.options.contains_key(&'i'));
        assert_eq!(cfg.timeout, Duration::from_millis(5000)); // default
        assert_eq!(cfg.invalid_action, "repeat"); // default
    }
}
