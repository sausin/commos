//! One party to a call: how to signal to them, their audio, and what they can hear.

use super::*;
use super::call::Event;
use super::sdp::{describe, Keying};
use crate::sip::codec::{AudioMedia, Codec};
use crate::sip::dtmf::TELEPHONE_EVENT_PT;
use crate::sip::g711::G711;
use crate::sip::leg::LegMedia;
use std::sync::atomic::Ordering;

/// Who a party is, as others see it.
#[derive(Clone, Default, Debug)]
pub(super) struct Who {
    pub number: String,
    pub name: Option<String>,
    /// An extension of ours, rather than somebody outside.
    pub internal: bool,
}

pub(super) struct Party {
    server: Arc<SipServer>,
    pub dialog: Arc<Dialog>,
    /// Their INVITE, while we have not answered it.
    ringing_us: Option<(SipMessage, Responder)>,
    rang: bool,
    pub media: LegMedia,
    /// What they can hear: everything they offered until the call is answered, then what was
    /// agreed.
    pub offer: AudioMedia,
    pub codec: Codec,
    pub te_pt: u8,
    keying: Keying,
    pub who: Who,
    /// Counted in [`SipServer::lines`].
    line: Option<String>,
    /// Being seen off by somebody else, who will hang up.
    pub seen_off: bool,
}

impl Party {
    /// Somebody calling us.
    pub async fn calling(
        server: &Arc<SipServer>,
        msg: SipMessage,
        resp: &Responder,
        who: Who,
    ) -> std::io::Result<Party> {
        let tag = message::rand_tag();
        let own = format!("<sip:commos@{}>", server.cfg.media_ip);
        let dialog = Arc::new(Dialog::from_invite(&msg, resp, &tag, &own));
        if !server.track_new(&dialog) {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        let body = String::from_utf8_lossy(msg.body()).into_owned();
        let mut media = LegMedia::bind().await?;
        media.peer = sdp::media_address(&body);
        let browser = webrtc::is_browser(&body) || (body.trim().is_empty() && resp.is_web());
        // SDES puts the media key in the SDP, so accept it only over encrypted signalling;
        // otherwise anyone who could overhear the call could read the key too.
        let theirs = (server.cfg.srtp && sdes::offers_savp(&body))
            .then(|| sdes::CryptoAttr::from_sdp(&body))
            .flatten();
        let keying = match theirs {
            _ if browser => {
                let rtc = webrtc::Rtc::new((!body.trim().is_empty()).then_some(&body)).ok_or(std::io::ErrorKind::Unsupported)?;
                let terms = rtc.terms.clone();
                media.rtc = Some(Box::new(rtc));
                media.peer = None; // until it has shown where it is
                Keying::Dtls(terms)
            }
            Some(k) if resp.is_secure() => {
                let (ours, session) = srtp_answer(&k);
                media.srtp = Some(session);
                Keying::Sdes(ours)
            }
            Some(_) => {
                tracing::warn!(peer = %resp.peer(), "caller offered SRTP over unencrypted signalling, \
                    which would expose the key; answering without. Use SIPS to encrypt calls.");
                Keying::Not
            }
            None => Keying::Not,
        };
        let offer = AudioMedia::parse(&body);
        // A delayed offer (no SDP) is answered with an offer of our own.
        let mut offer = if offer.pts.is_empty() { common_offer() } else { offer };
        if browser {
            offer.keep_phone_codecs();
        }
        if server.cfg.record_calls {
            offer.keep_g711(); // or only one side could be recorded
        }
        let party = Party {
            server: server.clone(),
            dialog,
            rang: false,
            codec: offer.preferred_audio().unwrap_or_else(|| Codec::g711(G711::Ulaw)),
            te_pt: offer.telephone_event_pt().unwrap_or(TELEPHONE_EVENT_PT),
            ringing_us: Some((msg, resp.clone())),
            media,
            offer,
            keying,
            who,
            line: None,
            seen_off: false,
        };
        party.dialog.internal.store(party.who.internal, Ordering::Relaxed);
        Ok(party)
    }

    /// Somebody who has answered our call.
    pub fn answered(
        server: &Arc<SipServer>,
        dialog: Arc<Dialog>,
        media: LegMedia,
        (codec, te_pt): (Codec, u8),
        keying: Keying,
        who: Who,
    ) -> Party {
        let mut p = Party {
            server: server.clone(),
            dialog,
            ringing_us: None,
            rang: false,
            media,
            offer: AudioMedia::of(std::slice::from_ref(&codec), te_pt),
            codec,
            te_pt,
            keying,
            who,
            line: None,
            seen_off: false,
        };
        p.dialog.internal.store(p.who.internal, Ordering::Relaxed);
        p.up();
        p
    }

    pub fn is_up(&self) -> bool {
        self.ringing_us.is_none()
    }

    /// The G.711 variant their audio is in, if it is.
    pub fn g711(&self) -> Option<G711> {
        G711::from_name(&self.codec.name)
    }

    /// Now on a call: show them as busy, and watch for them vanishing.
    fn up(&mut self) {
        if self.who.internal && self.line.is_none() {
            *self.server.lines.lock().expect("lines").entry(self.who.number.clone()).or_insert(0) += 1;
            self.line = Some(self.who.number.clone());
            self.server.lamp_changed(&self.who.number);
        }
        let (server, dialog) = (self.server.clone(), Arc::downgrade(&self.dialog));
        let heard = self.media.heard.clone();
        tokio::spawn(async move {
            // A phone that loses power never hangs up. If one falls silent, ask whether it is still
            // there; many are merely on hold or muted.
            const EVERY: Duration = Duration::from_secs(60);
            let mut before = heard.load(Ordering::Relaxed);
            loop {
                tokio::time::sleep(EVERY).await;
                let Some(d) = dialog.upgrade().filter(|d| !d.is_gone()) else { return };
                let now = heard.load(Ordering::Relaxed);
                if now == before {
                    let gone = match server.request_in(&d, "OPTIONS", &[], None).await {
                        None => true,
                        Some(r) => matches!(r.status(), Some(408 | 481)),
                    };
                    if gone {
                        tracing::info!(call_id = %d.call_id, "a party stopped responding; ending their call");
                        d.tell(Event::Gone(d.id));
                        return;
                    }
                }
                before = now;
            }
        });
    }

    /// Tell a caller their call is ringing.
    pub async fn ring(&mut self) {
        if let (Some((msg, resp)), false) = (&self.ringing_us, self.rang) {
            let r = self.server.response(msg, &self.dialog, 180, "Ringing", None, resp);
            let _ = resp.send(r.as_bytes()).await;
            self.dialog.responded(&r);
            self.rang = true;
        }
    }

    /// Let a caller who is not answered yet hear something: audio in `codec` follows.
    pub async fn hear_early(&mut self, codec: &Codec) {
        if let Some((msg, resp)) = &self.ringing_us {
            let only = AudioMedia::of(std::slice::from_ref(codec), self.te_pt);
            let ip = self.server.ip_towards(&self.dialog.flow());
            let sdp = self.dialog.sending_sdp(&describe(ip, self.media.port, &only, &self.keying));
            let r = self.server.response(msg, &self.dialog, 183, "Session Progress", Some(&sdp), resp);
            let _ = resp.send(r.as_bytes()).await;
            self.dialog.responded(&r);
        }
    }

    /// Answer a caller, agreeing on `codec`. Does nothing if they are already answered.
    pub async fn answer(&mut self, codec: Codec, te_pt: u8) {
        let Some((msg, resp)) = self.ringing_us.take() else { return };
        self.codec = codec;
        self.te_pt = te_pt;
        self.offer = AudioMedia::of(std::slice::from_ref(&self.codec), te_pt);
        let sdp = describe(self.server.ip_towards(&self.dialog.flow()), self.media.port, &self.offer, &self.keying);
        let sdp = self.dialog.sending_sdp(&sdp);
        let ok = self.server.response(&msg, &self.dialog, 200, "OK", Some(&sdp), &resp);
        self.server.respond_until_acked(&self.dialog, resp, ok);
        self.up();
    }

    /// Answer (or re-negotiate) so that we can play and hear audio ourselves. Returns the format,
    /// or `None` if they only do codecs we cannot generate.
    pub async fn answer_for_us(&mut self) -> Option<G711> {
        if !self.is_up() {
            let codec = self.offer.select_g711()?;
            let te = self.te_pt;
            self.answer(codec, te).await;
        } else if self.g711().is_none() {
            self.change_codec(&[Codec::g711(G711::Ulaw), Codec::g711(G711::Alaw)]).await;
        }
        self.g711()
    }

    /// Agree on a different codec with somebody already on a call.
    pub async fn change_codec(&mut self, to: &[Codec]) -> bool {
        let offer = AudioMedia::of(to, self.te_pt);
        let sdp = describe(self.server.ip_towards(&self.dialog.flow()), self.media.port, &offer, &self.keying);
        let sdp = self.dialog.sending_sdp(&sdp);
        let Some(body) = self.server.reinvite(&self.dialog, &sdp).await else { return false };
        let theirs = AudioMedia::parse(&body);
        match theirs.preferred_audio() {
            Some(c) if offer.offers(&c) => {
                self.codec = c;
                self.te_pt = theirs.telephone_event_pt().unwrap_or(self.te_pt);
                self.offer = AudioMedia::of(std::slice::from_ref(&self.codec), self.te_pt);
                true
            }
            _ => false,
        }
    }

    /// Say why there will be no call.
    pub fn refuse(&mut self, status: u16, reason: &str) {
        if let Some((msg, resp)) = self.ringing_us.take() {
            self.dialog.end();
            let r = self.server.response(&msg, &self.dialog, status, reason, None, &resp);
            self.server.respond_until_acked(&self.dialog, resp, r);
        }
    }
}

/// Whoever is left when a call is over is hung up on, however it ended.
impl Drop for Party {
    fn drop(&mut self) {
        if let Some(n) = &self.line {
            let mut lines = self.server.lines.lock().expect("lines");
            if let Some(count) = lines.get_mut(n) {
                *count -= 1;
                if *count == 0 {
                    lines.remove(n);
                }
            }
            drop(lines);
            self.server.lamp_changed(n);
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.ringing_us.is_some() {
            self.refuse(480, "Temporarily Unavailable");
        } else if !self.seen_off {
            self.server.bye(&self.dialog);
        }
    }
}

/// What we offer when it is up to us.
pub(super) fn common_offer() -> AudioMedia {
    AudioMedia::of(&[Codec::g711(G711::Ulaw), Codec::g711(G711::Alaw)], TELEPHONE_EVENT_PT)
}
