//! The session descriptions CommOS sends.

use super::*;
use crate::sip::codec::AudioMedia;

/// Which way audio flows, as we describe it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Flowing {
    Both,
    /// They have put us on hold: we may not send.
    OnlyToUs,
    Neither,
}

/// How a party's audio is encrypted.
pub(super) enum Keying {
    Not,
    /// With the key we have told them in the description.
    Sdes(sdes::CryptoAttr),
    /// With keys that are agreed on along the audio's own path: a browser.
    Dtls(webrtc::Terms),
}

/// Offer (or answer with) `codecs` at `ip:port`.
pub(super) fn describe(ip: IpAddr, port: u16, codecs: &AudioMedia, keying: &Keying) -> String {
    let (pts, rtpmaps) = codecs.reoffer_lines();
    let (proto, session, key) = match keying {
        Keying::Not => ("RTP/AVP", String::new(), String::new()),
        Keying::Sdes(c) => ("RTP/SAVP", String::new(), format!("{}\r\n", c.to_line())),
        Keying::Dtls(t) => ("UDP/TLS/RTP/SAVPF", t.session_lines(), t.lines(ip, port)),
    };
    format!(
        "v=0\r\n\
         o=commos 0 0 IN IP4 {ip}\r\n\
         s=CommOS\r\n\
         c=IN IP4 {ip}\r\n\
         t=0 0\r\n\
         {session}\
         m=audio {port} {proto} {pts}\r\n\
         {rtpmaps}\
         {key}\
         a=sendrecv\r\n"
    )
}

/// The same description as an answer: whoever is offering connects to us.
pub(super) fn as_answer(sdp: &str) -> String {
    sdp.replace("a=setup:actpass", "a=setup:passive")
}

/// The same description with a different direction.
pub(super) fn with_direction(sdp: &str, flowing: Flowing) -> String {
    let line = match flowing {
        Flowing::Both => "a=sendrecv",
        Flowing::OnlyToUs => "a=recvonly",
        Flowing::Neither => "a=inactive",
    };
    ["a=sendrecv", "a=recvonly", "a=inactive"].iter().fold(sdp.to_string(), |s, old| s.replace(old, line))
}

/// What a re-INVITE's description asks for: how audio should flow from now on, and whether that
/// amounts to hold.
pub(super) fn requested_direction(sdp: &str) -> (Flowing, bool) {
    let has = |s: &str| sdp.lines().any(|l| l.trim() == s);
    if has("a=sendonly") {
        (Flowing::OnlyToUs, true)
    } else if has("a=inactive") || (has("c=IN IP4 0.0.0.0") && !webrtc::is_browser(sdp)) {
        // The all-zeros address is how phones asked for hold before RFC 3264. From a browser it only
        // means that it has not worked out its own.
        (Flowing::Neither, true)
    } else {
        (Flowing::Both, false)
    }
}

/// Where an SDP says to send audio. Used until the first packet shows where they really are.
pub(super) fn media_address(sdp: &str) -> Option<SocketAddr> {
    let mut ip = None;
    let mut port = None;
    for line in sdp.lines().map(str::trim) {
        if let Some(c) = line.strip_prefix("c=IN IP4 ") {
            ip = c.split('/').next().and_then(|s| s.trim().parse::<IpAddr>().ok());
        } else if let Some(c) = line.strip_prefix("c=IN IP6 ") {
            ip = c.split('/').next().and_then(|s| s.trim().parse::<IpAddr>().ok());
        } else if let Some(m) = line.strip_prefix("m=audio ") {
            port = m.split_whitespace().next().and_then(|p| p.parse::<u16>().ok());
        }
    }
    let addr = SocketAddr::new(ip?, port?);
    (addr.port() != 0 && !addr.ip().is_unspecified()).then_some(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_is_recognised_and_answered_in_kind() {
        let sdp = |d: &str| format!("v=0\r\nc=IN IP4 10.0.0.9\r\nm=audio 5004 RTP/AVP 0\r\n{d}\r\n");
        assert_eq!(requested_direction(&sdp("a=sendonly")), (Flowing::OnlyToUs, true));
        assert_eq!(requested_direction(&sdp("a=inactive")), (Flowing::Neither, true));
        assert_eq!(requested_direction(&sdp("a=sendrecv")), (Flowing::Both, false));
        assert_eq!(requested_direction(&sdp("")), (Flowing::Both, false)); // sendrecv is the default
        assert!(requested_direction("c=IN IP4 0.0.0.0\r\nm=audio 5004 RTP/AVP 0\r\n").1);
        assert!(!requested_direction("m=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\n").1);

        let ours = describe("10.0.0.1".parse().unwrap(), 4000, &AudioMedia::parse(&sdp("")), &Keying::Not);
        assert!(with_direction(&ours, Flowing::OnlyToUs).contains("a=recvonly\r\n"));
        let back = with_direction(&with_direction(&ours, Flowing::Neither), Flowing::Both);
        assert_eq!(back, ours);
    }

    #[test]
    fn media_address_from_sdp() {
        let at = |s: &str| media_address(s).map(|a| a.to_string());
        assert_eq!(at("c=IN IP4 10.0.0.9\r\nm=audio 5004 RTP/AVP 0\r\n").as_deref(), Some("10.0.0.9:5004"));
        assert_eq!(at("c=IN IP4 0.0.0.0\r\nm=audio 5004 RTP/AVP 0\r\n"), None);
        assert_eq!(at("m=audio 5004 RTP/AVP 0\r\n"), None);
    }
}
