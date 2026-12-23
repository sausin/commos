//! A finite, deterministic workload over the per-packet hot paths (SRTP relay, SIP parse/respond, conference
//! mixing),
//! for profilers and before/after timing. Prints a checksum that must not change across an
//! optimisation, plus nothing timing-dependent.
//!
//! `cargo run --release --example hotpath [srtp|sip|mix|all] [iterations]`

#[allow(dead_code)]
#[path = "../src/sip/message.rs"]
mod message;
#[allow(dead_code)]
#[path = "../src/sip/g711.rs"]
mod g711;
#[allow(dead_code)]
#[path = "../src/sip/mix.rs"]
mod mix;
#[allow(dead_code)]
#[path = "../src/sip/srtp.rs"]
mod srtp;

fn fold(sum: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(sum, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// One encrypted call leg bridged to another: phone A encrypts, CommOS decrypts and re-encrypts.
fn srtp_relay(packets: u32) -> u64 {
    let mut phone = srtp::SrtpContext::new(&[1; 16], &[2; 14]);
    let mut inbound = srtp::SrtpContext::new(&[1; 16], &[2; 14]);
    let mut outbound = srtp::SrtpContext::new(&[3; 16], &[4; 14]);
    let mut rtp = vec![0x5a; 172]; // 12-byte header + 20 ms of G.711
    rtp[0] = 0x80;
    let (mut wire, mut relayed) = (Vec::new(), Vec::new());
    let mut sum = 0;
    for i in 0..packets {
        rtp[2..4].copy_from_slice(&(i as u16).to_be_bytes());
        rtp[4..8].copy_from_slice(&(i * 160).to_be_bytes());
        assert!(phone.protect_into(&rtp, &mut wire));
        let n = inbound.unprotect_in_place(&mut wire).expect("unprotect");
        assert!(outbound.protect_into(&wire[..n], &mut relayed));
        sum = fold(sum, &relayed[relayed.len() - srtp::AUTH_TAG_LEN..]);
    }
    sum
}

/// Parse a desk phone's REGISTER, read what the registrar reads, and build the 200.
fn sip_register(messages: u32) -> u64 {
    const REGISTER: &[u8] = b"REGISTER sip:192.168.1.10 SIP/2.0\r\n\
        Via: SIP/2.0/UDP 192.168.1.50:5060;branch=z9hG4bK1234567;rport\r\n\
        Max-Forwards: 70\r\n\
        From: \"Front Desk\" <sip:100@192.168.1.10>;tag=abc123\r\n\
        To: \"Front Desk\" <sip:100@192.168.1.10>\r\n\
        Call-ID: 1-55-66@192.168.1.50\r\n\
        CSeq: 2 REGISTER\r\n\
        Contact: <sip:100@192.168.1.50:5060;transport=udp>\r\n\
        Allow: INVITE, ACK, BYE, CANCEL, OPTIONS, NOTIFY, REFER, INFO\r\n\
        User-Agent: Yealink SIP-T46U 108.86.0.20\r\n\
        Allow-Events: talk,hold,conference,check-sync\r\n\
        Expires: 3600\r\n\
        Content-Length: 0\r\n\r\n";
    let mut sum = 0;
    for _ in 0..messages {
        let msg = message::parse(REGISTER).expect("parse");
        let extra = [
            ("Contact", msg.contact_uri().unwrap_or_default()),
            ("Expires", msg.expires().to_string()),
        ];
        sum = fold(sum, msg.register_aor().unwrap_or_default().as_bytes());
        sum = fold(sum, msg.user_agent().unwrap_or_default().as_bytes());
        sum = fold(sum, message::response_with(&msg, 200, "OK", &extra).as_bytes());
    }
    sum
}

/// A conference of 20, three of them speaking, for so many 20 ms frames.
fn conference(frames: u32) -> u64 {
    use g711::G711::{Alaw, Ulaw};
    let mut people: Vec<mix::Jitter> = (0..20).map(|_| mix::Jitter::default()).collect();
    let mut own = [0; mix::FRAME];
    let mut sum = 0;
    for i in 0..frames {
        let mut frame = mix::Frame::default();
        for (k, p) in people.iter_mut().enumerate() {
            let audio: [u8; mix::FRAME] =
                if k < 3 { std::array::from_fn(|s| (s as u32 * 7 + i + k as u32) as u8) } else { [0xff; mix::FRAME] };
            p.push(Ulaw, i as u16, &audio);
            if let Some(a) = p.pop() {
                frame.speaks(k as u64, a);
            }
        }
        for k in 0..20 {
            let codec = if k % 2 == 0 { Ulaw } else { Alaw };
            sum = fold(sum, &frame.heard_by(k, codec, &mut own)[..8]);
        }
    }
    sum
}

fn main() {
    let mut args = std::env::args().skip(1);
    let which = args.next().unwrap_or_else(|| "all".into());
    let n = args.next().and_then(|n| n.parse().ok()).unwrap_or(200_000);
    let does = |what| which == "all" || which == what;
    if does("srtp") {
        println!("srtp {:016x}", srtp_relay(n));
    }
    if does("sip") {
        println!("sip {:016x}", sip_register(n));
    }
    if does("mix") {
        println!("mix {:016x}", conference(n));
    }
}
