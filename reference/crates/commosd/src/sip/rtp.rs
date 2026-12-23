//! The RTP relay between the two parties of a call (Volume 7).
//!
//! Relays packets untouched — no transcoding — terminating SRTP separately on each leg, so an
//! encrypted party can talk to a plain one and the two never share keys. Hold, transfer and
//! recording all happen here because this is the one place both parties' audio passes through.

use std::sync::Arc;
use std::time::Duration;

use super::g711::G711;
use super::mix::Pair;
use super::leg::{LegMedia, MAX_RTP};
use crate::recorder::Recorder;

/// One side of a call: A is normally whoever placed it, B whoever it was placed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Leg {
    A,
    B,
}

/// Whether the two parties hear each other or somebody is on hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldState {
    Active,
    /// The named leg put the call on hold: the *other* leg hears music.
    Held(Leg),
    /// The platform put the call on hold: both legs hear music.
    Both,
}

/// Fixed RTP header length (no CSRC/extension — the common case for desk phones).
const RTP_HEADER_LEN: usize = 12;
/// 20 ms of 8 kHz G.711.
const FRAME_BYTES: usize = 160;

/// A hold-music loop already in the call's codec, plus the payload type to send it as.
pub struct MohLoop {
    pub audio: Arc<[u8]>,
    pub payload_type: u8,
}

/// Records a call: both sides together if we understand the codec, otherwise only side A, as it came.
pub struct Tape {
    recorder: Recorder,
    both: Option<(Pair, u8)>,
    ready: Vec<u8>,
}

impl Tape {
    pub fn new(recorder: Recorder, codec: Option<G711>) -> Self {
        Tape { recorder, both: codec.map(|g| (Pair::new(g), g.payload_type())), ready: Vec::new() }
    }

    fn hear(&mut self, from: Leg, packet: &[u8]) {
        match &mut self.both {
            Some((pair, pt)) => {
                if packet.len() > RTP_HEADER_LEN && packet[1] & 0x7f == *pt {
                    pair.push((from == Leg::B) as usize, &packet[RTP_HEADER_LEN..], &mut self.ready);
                    self.recorder.write(&self.ready);
                    self.ready.clear();
                }
            }
            None if from == Leg::A => record_payload(&self.recorder, packet),
            None => {}
        }
    }
}

impl Drop for Tape {
    fn drop(&mut self) {
        if let Some((pair, _)) = &mut self.both {
            pair.finish(&mut self.ready);
            self.recorder.write(&self.ready);
        }
    }
}

/// How two parties are connected right now.
pub struct Relay {
    pub hold: HoldState,
    tape: Option<Tape>,
    pub moh: Option<MohLoop>,
    /// Where in the hold music we are, so it carries on rather than starting over.
    moh_pos: usize,
}

impl Relay {
    pub fn new(tape: Option<Tape>, moh: Option<MohLoop>) -> Self {
        let moh = moh.filter(|m| !m.audio.is_empty());
        Relay { hold: HoldState::Active, tape, moh, moh_pos: 0 }
    }

    /// Pass audio between the two parties. Runs until dropped (or a socket fails), and can be
    /// dropped at any time to change something and then run again.
    pub async fn run(&mut self, a: &mut LegMedia, b: &mut LegMedia) {
        let mut buf_a = [0u8; MAX_RTP];
        let mut buf_b = [0u8; MAX_RTP];
        let hold = self.hold;
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                r = a.recv(&mut buf_a) => match r {
                    Ok(Some(n)) => {
                        if let Some(t) = &mut self.tape {
                            t.hear(Leg::A, &buf_a[..n]);
                        }
                        if hold == HoldState::Active {
                            b.send(&buf_a[..n]).await;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => return,
                },
                r = b.recv(&mut buf_b) => match r {
                    Ok(Some(n)) => {
                        if let Some(t) = &mut self.tape {
                            t.hear(Leg::B, &buf_b[..n]);
                        }
                        if hold == HoldState::Active {
                            a.send(&buf_b[..n]).await;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => return,
                },
                // Disabled unless somebody is on hold, so an ordinary call has no timer wakeups.
                _ = ticker.tick(), if hold != HoldState::Active && self.moh.is_some() => {
                    let Some(m) = &self.moh else { continue };
                    let end = (self.moh_pos + FRAME_BYTES).min(m.audio.len());
                    let frame = &m.audio[self.moh_pos..end];
                    if hold != HoldState::Held(Leg::A) {
                        a.send_audio(m.payload_type, frame, self.moh_pos == 0).await;
                    }
                    if hold != HoldState::Held(Leg::B) {
                        b.send_audio(m.payload_type, frame, self.moh_pos == 0).await;
                    }
                    self.moh_pos = if end == m.audio.len() { 0 } else { end };
                }
            }
        }
    }
}

/// Record one RTP packet's **payload**, as negotiated — no transcoding (Volume 7: store audio
/// as-is; the consumer decodes).
fn record_payload(rec: &Recorder, packet: &[u8]) {
    if packet.len() > RTP_HEADER_LEN {
        rec.write(&packet[RTP_HEADER_LEN..]);
    }
}

/// Send a party's audio back to them (the echo test) until the future is dropped.
pub async fn echo(leg: &mut LegMedia, recorder: Option<&Recorder>) {
    let mut buf = [0u8; MAX_RTP];
    while let Ok(r) = leg.recv(&mut buf).await {
        let Some(n) = r else { continue };
        if let Some(rec) = recorder {
            record_payload(rec, &buf[..n]);
        }
        leg.send(&buf[..n]).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::UdpSocket;
    use super::super::srtp::{random_key_salt, split_key_salt, SrtpContext, SrtpSession};
    use tokio::time::timeout;

    /// A relay on a task of its own, whose hold state can be changed.
    struct Bridge(tokio::task::JoinHandle<()>, tokio::sync::mpsc::UnboundedSender<HoldState>);

    impl Bridge {
        fn set_hold(&self, h: HoldState) {
            self.1.send(h).unwrap();
        }
    }
    impl Drop for Bridge {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    /// A bridge between two fresh loopback legs, and the addresses their phones send to.
    async fn bridge(
        srtp_a: Option<SrtpSession>,
        srtp_b: Option<SrtpSession>,
        moh: Option<MohLoop>,
    ) -> (Bridge, SocketAddr, SocketAddr) {
        let mut a = LegMedia::bind().await.unwrap();
        let mut b = LegMedia::bind().await.unwrap();
        (a.srtp, b.srtp) = (srtp_a, srtp_b);
        let addr = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let (pa, pb) = (addr(a.port), addr(b.port));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut relay = Relay::new(None, moh);
            loop {
                tokio::select! {
                    h = rx.recv() => match h {
                        Some(h) => relay.hold = h,
                        None => return,
                    },
                    _ = relay.run(&mut a, &mut b) => return,
                }
            }
        });
        (Bridge(task, tx), pa, pb)
    }

    /// Drive two local UDP "phones" through a [`bind_bridge`] and assert the relay carries a
    /// packet A→B and B→A once each leg has latched onto its peer.
    #[tokio::test]
    async fn bridge_relays_both_directions() {
        let (bridge, leg_a, leg_b) = bridge(None, None, None).await;

        // Two "phones", each bound to its own local port.
        let phone_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // Prime each leg so the bridge latches onto both peers' addresses.
        phone_a.send_to(b"latch-a", leg_a).await.unwrap();
        phone_b.send_to(b"latch-b", leg_b).await.unwrap();

        // Give the bridge a moment to receive the priming datagrams and latch.
        let mut scratch = [0u8; 2048];
        // Drain any relayed priming packets (order-dependent; ignore what lands here).
        let _ = timeout(Duration::from_millis(50), phone_a.recv_from(&mut scratch)).await;
        let _ = timeout(Duration::from_millis(50), phone_b.recv_from(&mut scratch)).await;

        // A → B: a packet phone-A sends to leg A must arrive at phone-B via leg B.
        phone_a.send_to(b"hello-b", leg_a).await.unwrap();
        let mut buf = [0u8; 2048];
        let (n, _) = timeout(Duration::from_secs(1), phone_b.recv_from(&mut buf))
            .await
            .expect("A→B relay timed out")
            .expect("recv A→B");
        assert_eq!(&buf[..n], b"hello-b");

        // B → A: a packet phone-B sends to leg B must arrive at phone-A via leg A.
        phone_b.send_to(b"hello-a", leg_b).await.unwrap();
        let (n, _) = timeout(Duration::from_secs(1), phone_a.recv_from(&mut buf))
            .await
            .expect("B→A relay timed out")
            .expect("recv B→A");
        assert_eq!(&buf[..n], b"hello-a");

        drop(bridge);
    }

    /// A B2BUA terminates SRTP per leg: a packet phone-A encrypts with its key must arrive at
    /// phone-B decryptable with a *different* key — the bridge decrypts leg A and re-encrypts for
    /// leg B, so the two legs never share key material and the media is only plaintext in between.
    #[tokio::test]
    async fn bridge_reencrypts_srtp_across_legs() {
        // Key A: phone A ↔ the caller leg. Key B: the callee leg ↔ phone B. Distinct keys.
        let ka = random_key_salt();
        let kb = random_key_salt();
        let ctx = |ks: &[u8; 30]| {
            let (k, s) = split_key_salt(ks);
            SrtpContext::new(&k, &s)
        };
        // Leg A decrypts what phone A sends (key A); leg B encrypts toward phone B (key B). The
        // unused directions get throwaway keys.
        let srtp_a = SrtpSession { inbound: ctx(&ka), outbound: ctx(&random_key_salt()) };
        let srtp_b = SrtpSession { inbound: ctx(&random_key_salt()), outbound: ctx(&kb) };

        let (bridge, leg_a, leg_b) = bridge(Some(srtp_a), Some(srtp_b), None).await;

        let phone_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        // Latch leg B's peer (the datagram fails SRTP auth and is dropped, but latching happens
        // first), so the bridge knows where to forward re-encrypted audio.
        phone_b.send_to(b"latch", leg_b).await.unwrap();
        let mut scratch = [0u8; 2048];
        let _ = timeout(Duration::from_millis(50), phone_a.recv_from(&mut scratch)).await;

        // phone A encrypts an RTP packet with key A and sends it to leg A.
        let mut a_out = ctx(&ka);
        let mut rtp = vec![0x80, 0x00, 0x00, 0x2a]; // V=2, PT=0, seq=42
        rtp.extend_from_slice(&0u32.to_be_bytes()); // timestamp
        rtp.extend_from_slice(&0x11u32.to_be_bytes()); // SSRC
        rtp.extend_from_slice(b"secret-audio");
        let sent = a_out.protect(&rtp).expect("protect");
        phone_a.send_to(&sent, leg_a).await.unwrap();

        // phone B receives an SRTP packet it can decrypt only with key B → the original plaintext.
        let mut buf = [0u8; 2048];
        let (n, _) = timeout(Duration::from_secs(1), phone_b.recv_from(&mut buf))
            .await
            .expect("A→B SRTP relay timed out")
            .expect("recv A→B");
        // The re-encrypted wire bytes are not phone A's ciphertext (different key) …
        assert_ne!(&buf[..n], &sent[..], "bridge must re-encrypt, not forward leg-A ciphertext");
        // … and decrypt with key B back to exactly what phone A sent.
        let mut b_in = ctx(&kb);
        let recovered = b_in.unprotect(&buf[..n]).expect("phone B decrypts with key B");
        assert_eq!(recovered, rtp);

        drop(bridge);
    }

    /// While a leg is held the other leg hears music-on-hold (not silence), and relaying is
    /// suspended; on resume the two-way relay comes back.
    #[tokio::test]
    async fn hold_streams_moh_to_other_leg_then_resume_relays() {
        // A one-frame MoH loop with a recognisable payload (0xAB × 160), PCMU payload type.
        let moh = MohLoop { audio: vec![0xAB; FRAME_BYTES].into(), payload_type: 0 };
        let (bridge, leg_a, leg_b) = bridge(None, None, Some(moh)).await;

        let phone_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Latch both legs.
        phone_a.send_to(b"latch-a", leg_a).await.unwrap();
        phone_b.send_to(b"latch-b", leg_b).await.unwrap();
        let mut scratch = [0u8; 2048];
        let _ = timeout(Duration::from_millis(50), phone_a.recv_from(&mut scratch)).await;
        let _ = timeout(Duration::from_millis(50), phone_b.recv_from(&mut scratch)).await;

        // Caller (leg A) holds → phone B (the other leg) receives MoH RTP frames.
        bridge.set_hold(HoldState::Held(Leg::A));
        let mut buf = [0u8; 2048];
        let (n, _) = timeout(Duration::from_secs(1), phone_b.recv_from(&mut buf))
            .await
            .expect("MoH should reach the held leg")
            .expect("recv MoH");
        assert!(n > RTP_HEADER_LEN, "MoH packet carries an RTP header + payload");
        assert!(
            buf[RTP_HEADER_LEN..n].iter().all(|&b| b == 0xAB),
            "the held leg hears the music-on-hold payload"
        );

        // Resume → relay works again. Drain any buffered MoH, then relay a packet A→B.
        bridge.set_hold(HoldState::Active);
        let drain_until = tokio::time::Instant::now() + Duration::from_millis(80);
        while tokio::time::Instant::now() < drain_until {
            let _ = timeout(Duration::from_millis(20), phone_b.recv_from(&mut scratch)).await;
        }
        phone_a.send_to(b"relayed-after-resume", leg_a).await.unwrap();
        let relayed = timeout(Duration::from_secs(1), async {
            loop {
                let (n, _) = phone_b.recv_from(&mut buf).await.unwrap();
                if &buf[..n] == b"relayed-after-resume" {
                    break;
                }
            }
        })
        .await;
        assert!(relayed.is_ok(), "two-way relay resumes once hold ends");

        drop(bridge);
    }

    /// Hold music starts at the 20 ms cadence however long the call was active beforehand: the
    /// ticks that passed while nothing was held must not be replayed as a burst.
    #[tokio::test]
    async fn hold_after_long_active_period_does_not_burst() {
        let moh = MohLoop { audio: vec![0xAB; FRAME_BYTES].into(), payload_type: 0 };
        let (bridge, _leg_a, leg_b) = bridge(None, None, Some(moh)).await;
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        phone_b.send_to(b"latch-b", leg_b).await.unwrap();

        // 1 s of active call = 50 ticks that a burst would replay at once.
        tokio::time::sleep(Duration::from_secs(1)).await;
        bridge.set_hold(HoldState::Held(Leg::A));
        let mut buf = [0u8; 2048];
        let mut frames = 0;
        let _ = timeout(Duration::from_millis(200), async {
            loop {
                phone_b.recv_from(&mut buf).await.unwrap();
                frames += 1;
            }
        })
        .await;
        // ~10 frames are due in 200 ms; leave slack for a loaded machine.
        assert!((1..=25).contains(&frames), "expected ~10 paced frames, got {frames}");
    }

    /// The echo path records the caller's payload (RTP header stripped, runts ignored), and tearing
    /// the media down is what finishes the recording.
    #[tokio::test]
    async fn echo_records_caller_payload_until_torn_down() {
        use crate::recorder::{tests::{root, tmp}, RecordingWriter};
        use commos_core::common::Uuid;
        let dir = tmp("echo");
        let (tx, mut done) = tokio::sync::mpsc::unbounded_channel();
        let writer = RecordingWriter::start(vec![root(&dir, false)], "n".into(), tx).unwrap();
        let rec = writer.recorder(Uuid::now_v7(), Uuid::now_v7());
        let mut leg = LegMedia::bind().await.unwrap();
        let port = leg.port;
        let task = tokio::spawn(async move { echo(&mut leg, Some(&rec)).await });
        let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let mut buf = [0u8; 2048];
        for payload in [&b""[..], b"AUDIO"] {
            let mut pkt = vec![0u8; RTP_HEADER_LEN];
            pkt.extend_from_slice(payload);
            phone.send_to(&pkt, echo).await.unwrap();
            let (n, _) = timeout(Duration::from_secs(1), phone.recv_from(&mut buf))
                .await
                .expect("echo timed out")
                .expect("recv echo");
            assert_eq!(&buf[..n], &pkt[..]);
        }
        task.abort();
        let f = timeout(Duration::from_secs(5), done.recv()).await.expect("not finished").unwrap();
        assert_eq!(std::fs::read(&f.path).unwrap(), b"AUDIO");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Hold music to an encrypted party must be decryptable and must not disturb the call's own
    /// stream when it resumes.
    #[tokio::test]
    async fn srtp_survives_hold_music_and_resume() {
        let (ka, kb) = (random_key_salt(), random_key_salt());
        let ctx = |ks: &[u8; 30]| {
            let (k, s) = split_key_salt(ks);
            SrtpContext::new(&k, &s)
        };
        let session = SrtpSession { inbound: ctx(&ka), outbound: ctx(&kb) };
        let moh = MohLoop { audio: vec![0xAB; FRAME_BYTES].into(), payload_type: 0 };
        let (bridge, leg_a, leg_b) = bridge(None, Some(session), Some(moh)).await;
        let phone_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        phone_b.send_to(b"latch", leg_b).await.unwrap();
        let mut b_in = ctx(&kb);
        let packet = |seq: u16| {
            let mut p = vec![0x80, 0];
            p.extend_from_slice(&seq.to_be_bytes());
            p.extend_from_slice(&[0, 0, 0, 0, 9, 9, 9, 9]);
            p.extend_from_slice(&[seq as u8; 20]);
            p
        };
        let mut buf = [0u8; 2048];
        for round in 0..3u16 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            phone_a.send_to(&packet(60000 + round), leg_a).await.unwrap();
            let got = timeout(Duration::from_secs(1), async {
                loop {
                    let (n, _) = phone_b.recv_from(&mut buf).await.unwrap();
                    let n = b_in.unprotect_in_place(&mut buf[..n]).expect("must authenticate");
                    if buf[8..12] == [9, 9, 9, 9] {
                        break buf[..n].to_vec();
                    }
                }
            })
            .await
            .expect("relayed packet");
            assert_eq!(got, packet(60000 + round));
            bridge.set_hold(HoldState::Held(Leg::A));
            tokio::time::sleep(Duration::from_millis(70)).await;
            bridge.set_hold(HoldState::Active);
        }
    }

    #[tokio::test]
    async fn a_recording_has_both_sides_but_not_keys() {
        use crate::recorder::{tests::{root, tmp}, RecordingWriter};
        use commos_core::common::Uuid;
        let dir = tmp("both");
        let (tx, mut done) = tokio::sync::mpsc::unbounded_channel();
        let writer = RecordingWriter::start(vec![root(&dir, false)], "n".into(), tx).unwrap();
        let mut tape = Tape::new(writer.recorder(Uuid::now_v7(), Uuid::now_v7()), Some(G711::Ulaw));
        let packet = |pt: u8, audio: &[u8]| [&[0x80, pt, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], audio].concat();
        tape.hear(Leg::A, &packet(0, &[0xff; 160]));
        tape.hear(Leg::A, &packet(101, &[1; 4]));
        tape.hear(Leg::B, &packet(0, &[0x20; 160])); // over the other's silence
        tape.hear(Leg::B, &packet(0, &[0x30; 160]));
        drop(tape);
        let f = done.recv().await.unwrap();
        assert_eq!(std::fs::read(f.path).unwrap(), [[0x20u8; 160], [0x30; 160]].concat());
        let _ = std::fs::remove_dir_all(dir);
    }
}
