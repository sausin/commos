//! Ringing phones and trunks.

use super::*;
use super::party::{Party, Who};
use super::sdp::{describe, Keying};
use super::uac::{Failure, Invite};
use crate::control::dest::Dest;
use crate::control::registrations::Registration;
use crate::sip::codec::{AudioMedia, Codec};
use crate::sip::dtmf::TELEPHONE_EVENT_PT;
use crate::sip::g711::G711;
use crate::sip::leg::LegMedia;
use commos_core::entities::gateway::Gateway;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

/// How long a phone gets to react at all before it is taken to be switched off.
const PHONE_SILENT: Duration = Duration::from_secs(10);
/// The same for a carrier, after which the next one is tried.
const TRUNK_SILENT: Duration = Duration::from_secs(4);

/// Something to ring.
pub(super) enum Target {
    Phone(Registration),
    Trunk { gateways: Vec<Gateway>, number: String },
}

/// How ringing ended.
pub(super) enum Rung {
    Answered(Box<Party>),
    /// Busy or declined, with the status they gave.
    Declined(u16),
    NoAnswer,
    /// It never rang.
    Failed(u16),
}

/// What the call being placed should look like to whoever answers.
#[derive(Clone)]
pub(super) struct Placing {
    pub call_id: Uuid,
    /// Who it is from.
    pub from: Who,
    /// The outside number of ours that this call came in on, if it did.
    pub via_did: Option<String>,
    pub offer: AudioMedia,
    /// Where audio that a carrier sends before the call is answered goes, frame by frame (G.711 only).
    pub early: Option<mpsc::UnboundedSender<(Codec, Vec<u8>)>>,
    /// The phone should answer by itself, on its loudspeaker.
    pub intercom: bool,
}

impl SipServer {
    /// The phones (or trunk) that a destination rings directly. Empty if it is offline, or is not
    /// something that rings, or does not want to be disturbed.
    pub(super) async fn targets(&self, dest: &Dest, payer: &str) -> Vec<Target> {
        match dest {
            Dest::Extension(n) if self.svc.table.get().await.quiet.contains(n) => Vec::new(),
            Dest::Extension(n) => {
                let phones = self.phones(n).await;
                if phones.is_empty() && !self.is_ours(n).await {
                    // A bare outside number in a ring group or forwarding rule.
                    return self.trunk_target(n, payer).await.into_iter().collect();
                }
                phones.into_iter().map(Target::Phone).collect()
            }
            Dest::External(n) => self.trunk_target(n, payer).await.into_iter().collect(),
            _ => Vec::new(),
        }
    }

    async fn trunk_target(&self, number: &str, payer: &str) -> Option<Target> {
        let (gateways, number) = self.way_out(number, payer, false).await.ok()?;
        Some(Target::Trunk { gateways, number })
    }

    /// The registered phones for an extension, which its route may put under another name.
    pub(super) async fn phones(&self, number: &str) -> Vec<Registration> {
        let regs = &self.svc.registrations;
        let table = self.svc.table.get().await;
        if let Some(Dest::Extension(user)) = table.extensions.get(number).map(|d| Dest::parse(d)) {
            let phones = regs.for_user(self.cfg.tenant, &user);
            if !phones.is_empty() {
                return phones;
            }
        }
        regs.for_user(self.cfg.tenant, number)
    }

    /// Ring all of `targets` at once, for up to `ring`. The first to answer wins and the rest stop
    /// ringing. Dropping the future stops them all.
    pub(super) async fn ring_all(self: &Arc<Self>, targets: Vec<Target>, placing: &Placing, ring: Duration) -> Rung {
        type Ringing<'a> = Pin<Box<dyn Future<Output = Rung> + Send + 'a>>;
        let mut ringing: Vec<Ringing> = targets
            .into_iter()
            .map(|t| -> Ringing {
                match t {
                    Target::Phone(reg) => Box::pin(self.ring_phone(reg, placing, ring)),
                    Target::Trunk { gateways, number } => Box::pin(self.ring_trunk(gateways, number, placing, ring)),
                }
            })
            .collect();
        let mut best = None;
        std::future::poll_fn(|cx| {
            let mut i = 0;
            while i < ringing.len() {
                match ringing[i].as_mut().poll(cx) {
                    Poll::Pending => i += 1,
                    Poll::Ready(r) => {
                        drop(ringing.swap_remove(i));
                        if matches!(r, Rung::Answered(_)) {
                            return Poll::Ready(r);
                        }
                        // Of several failures, report the one that says most: somebody's phone
                        // rang, then somebody was busy, then nothing worked at all.
                        let rank = |r: &Rung| match r {
                            Rung::NoAnswer => 2,
                            Rung::Declined(_) => 1,
                            _ => 0,
                        };
                        if best.as_ref().is_none_or(|b| rank(&r) > rank(b)) {
                            best = Some(r);
                        }
                    }
                }
            }
            if ringing.is_empty() {
                Poll::Ready(best.take().unwrap_or(Rung::Failed(480)))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    async fn ring_phone(self: &Arc<Self>, reg: Registration, placing: &Placing, ring: Duration) -> Rung {
        let Some(flow) = self.flow_to_phone(&reg).await else {
            tracing::warn!(contact = %reg.contact, "cannot reach phone: its contact address does not resolve");
            return Rung::Failed(480);
        };
        let name = match &placing.from.name {
            Some(n) => Some(n.clone()),
            None => self.display_name(placing.call_id).await,
        };
        let from = |tag: &str| {
            caller_from_header(self.cfg.media_ip, Some(&placing.from.number), name.as_deref(), tag)
        };
        let who = Who { number: reg.user().to_string(), name: None, internal: true };
        let extra = match placing.intercom {
            // There is no one standard way to ask; these are what phones understand.
            true => vec![
                ("Call-Info", format!("<sip:{}>;answer-after=0", self.cfg.media_ip)),
                ("Alert-Info", format!("<http://{}>;info=alert-autoanswer;delay=0", self.cfg.media_ip)),
            ],
            false => vec![],
        };
        let _ringing = self.ringing_at(&who.number, placing.call_id);
        // Only over encrypted signalling: the key travels in it.
        let secure = self.cfg.srtp && flow.is_secure();
        self.place(Leg { flow, uri: reg.contact.clone(), to: format!("<{}>", reg.aor), from: &from, extra, creds: None, secure, silent: PHONE_SILENT, who }, placing, ring)
            .await
    }

    /// How to reach a registered phone: along the connection it registered over if that is the
    /// only way, otherwise at the address it gave.
    pub(super) async fn flow_to_phone(&self, reg: &Registration) -> Option<Responder> {
        match &reg.flow {
            Some(f @ Responder::Stream { tx, .. }) => (!tx.is_closed()).then(|| f.clone()),
            Some(f) => Some(self.flow_towards(f, &reg.contact).await),
            None => self.udp_to(resolve_contact_addr(&reg.contact).await?),
        }
    }

    async fn ring_trunk(
        self: &Arc<Self>,
        gateways: Vec<Gateway>,
        number: String,
        placing: &Placing,
        ring: Duration,
    ) -> Rung {
        let table = self.svc.table.get().await;
        let mut last = Rung::Failed(503);
        for gw in gateways {
            let address = gw.address.clone().unwrap_or_default();
            let Some(flow) = self.flow_to(&address).await else {
                tracing::warn!(gateway = %address, "trunk cannot be reached; trying the next");
                continue;
            };
            let secure = self.cfg.srtp && flow.is_secure();
            let trunk = table.trunk_of(&gw);
            let creds = trunk.and_then(|t| t.credentials());
            // Carriers reject (or bill to nobody) a caller they do not know, so show a number of
            // ours: the caller's own, the one this call came in on, the line's, or the account.
            let own = placing.from.internal.then(|| table.did_for(&placing.from.number, gw.carrier_id)).flatten();
            let from_number = own
                .or(placing.via_did.as_deref().filter(|n| table.is_with(n, gw.carrier_id)))
                .or(trunk.and_then(|t| t.caller_id()))
                .or(creds.as_ref().map(|(u, _)| u.as_str()))
                .unwrap_or("commos");
            let host = trunks::host_of(&address);
            let ours = self.ip_towards(&flow).to_string();
            let (from_user, from_host) = match &creds {
                Some((user, _)) if trunk.is_some_and(|t| t.from_account()) => (user.as_str(), host),
                Some(_) => (from_number, host),
                None => (from_number, ours.as_str()),
            };
            let extra = match from_user == from_number {
                true => vec![],
                false => vec![("P-Asserted-Identity", format!("<sip:{from_number}@{from_host}>"))],
            };
            let from = |tag: &str| format!("<sip:{from_user}@{from_host}>;tag={tag}");
            let uri = format!("sip:{number}@{host}");
            let leg = Leg {
                flow,
                to: format!("<{uri}>"),
                uri,
                from: &from,
                extra,
                creds: creds.clone(),
                secure: self.cfg.trunk_srtp || secure,
                silent: TRUNK_SILENT,
                who: Who { number: number.clone(), name: None, internal: false },
            };
            tracing::info!(call_id = %placing.call_id, gateway = %address, %number, "placing call through trunk");
            last = self.place(leg, placing, ring).await;
            match &last {
                // The carrier could not take it; another may.
                Rung::Failed(code) if *code == 408 || *code >= 500 || matches!(code, 401 | 403 | 407) => {
                    tracing::warn!(gateway = %address, code, "trunk did not take the call; trying the next");
                }
                _ => return last,
            }
        }
        last
    }

    /// Call one party and see it through to an answer.
    async fn place(self: &Arc<Self>, leg: Leg<'_>, placing: &Placing, ring: Duration) -> Rung {
        let until = tokio::time::Instant::now() + ring;
        let mut secure = leg.secure;
        loop {
            let Ok(mut media) = LegMedia::bind().await else {
                tracing::error!("cannot open a socket for a call's audio");
                return Rung::Failed(500);
            };
            let key = secure.then(srtp::random_key_salt);
            let mut keying = key.map_or(Keying::Not, |key_salt| Keying::Sdes(sdes::CryptoAttr { tag: 1, key_salt }));
            if leg.flow.is_web() {
                let Some(rtc) = webrtc::Rtc::new(None) else { return Rung::Failed(488) };
                keying = Keying::Dtls(rtc.terms.clone());
                media.rtc = Some(Box::new(rtc));
            }
            let sdp = describe(self.ip_towards(&leg.flow), media.port, &placing.offer, &keying);
            let from = (leg.from)(&message::rand_tag());
            // Our own for every phone rung, or two of them could not be told apart.
            let sip_call_id = format!("{}@{}", message::rand_tag(), self.cfg.media_ip);
            let mut headers = vec![
                ("From", from.clone()),
                ("To", leg.to.clone()),
                ("Call-ID", sip_call_id.clone()),
                ("Contact", self.contact("commos", &leg.flow)),
            ];
            headers.extend(leg.extra.iter().cloned());
            let dialog = Arc::new(Dialog::new(sip_call_id, leg.flow.clone(), from, leg.to.clone(), leg.uri.clone()));
            let sdp = dialog.sending_sdp(&sdp);
            let (progress, mut sdps) = mpsc::unbounded_channel();
            let inviting = self.invite(
                    Invite {
                        flow: leg.flow.clone(),
                        uri: leg.uri.clone(),
                        headers,
                        cseq: 1,
                        sdp,
                        creds: leg.creds.clone(),
                        ring: until.saturating_duration_since(tokio::time::Instant::now()),
                        no_reply: leg.silent,
                    },
                    |m| {
                        if !m.body().is_empty() {
                            let _ = progress.send(String::from_utf8_lossy(m.body()).into_owned());
                        }
                    },
                );
            let early = placing.early.as_ref().filter(|_| key.is_none() && !leg.who.internal);
            let result = tokio::select! {
                r = inviting => r,
                _ = async {
                    if let Some((to, sdp)) = early.zip(sdps.recv().await) {
                        pass_on_early(&mut media, &sdp, to).await;
                    }
                    std::future::pending::<()>().await
                } => unreachable!("never finishes"),
            };
            let (resp, cseq) = match result {
                Ok(ok) => ok,
                // It cannot do encryption, and we would rather have the call.
                Err(Failure::Refused(415 | 488 | 606)) if secure => {
                    secure = false;
                    continue;
                }
                Err(Failure::Refused(code @ (486 | 600 | 603))) => return Rung::Declined(code),
                Err(Failure::Refused(480 | 408)) if leg.who.internal => return Rung::NoAnswer,
                Err(Failure::Refused(code)) => {
                    tracing::info!(to = %leg.uri, code, "call refused");
                    return Rung::Failed(code);
                }
                Err(Failure::NoAnswer) => return Rung::NoAnswer,
                Err(Failure::Silent) => {
                    tracing::info!(to = %leg.uri, "no response at all; is it switched on?");
                    return Rung::Failed(408);
                }
            };
            self.track(&dialog);
            self.accept(&dialog, &resp, cseq).await;

            let body = String::from_utf8_lossy(resp.body());
            let answer = AudioMedia::parse(&body);
            let codec = answer
                .preferred_audio()
                .or_else(|| placing.offer.preferred_audio())
                .unwrap_or_else(|| Codec::g711(G711::Ulaw));
            let te_pt = answer
                .telephone_event_pt()
                .or_else(|| placing.offer.telephone_event_pt())
                .unwrap_or(TELEPHONE_EVENT_PT);
            if let Some(rtc) = &mut media.rtc {
                if !rtc.expect(&body) {
                    tracing::warn!(to = %leg.uri, "a browser answered without saying who it is; no audio is possible");
                }
            } else {
                media.peer = sdp::media_address(&body);
                match key.zip(sdes::CryptoAttr::from_sdp(&body)) {
                    Some((k, theirs)) => media.srtp = Some(srtp_offered(&k, &theirs)),
                    None => keying = Keying::Not,
                }
            }
            let party = Party::answered(self, dialog, media, (codec, te_pt), keying, leg.who.clone());
            return Rung::Answered(Box::new(party));
        }
    }

    /// The operator's text to show on a called phone when the caller has no name: one line of
    /// their file, a different one per call if it has several.
    async fn display_name(&self, call_id: Uuid) -> Option<String> {
        let content = tokio::fs::read_to_string(&self.cfg.display_name_file).await.ok()?;
        let lines: Vec<&str> = content.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let pick: usize = call_id.to_string().bytes().map(usize::from).sum();
        let name = sip_display_name(lines.get(pick % lines.len().max(1))?);
        (!name.is_empty()).then_some(name)
    }
}

/// Pass on what a carrier says before the call is answered, as described by the `sdp` of its
/// provisional response. Never returns unless there is nothing more to pass on.
async fn pass_on_early(media: &mut LegMedia, sdp: &str, to: &mpsc::UnboundedSender<(Codec, Vec<u8>)>) {
    let Some(codec) = AudioMedia::parse(sdp).preferred_audio().filter(|c| G711::from_name(&c.name).is_some()) else {
        return;
    };
    media.peer = sdp::media_address(sdp);
    let mut buf = [0u8; crate::sip::leg::MAX_RTP];
    while let Ok(n) = media.recv(&mut buf).await {
        let Some(packet) = n.map(|n| &buf[..n]) else { continue };
        if packet.len() > 12 && packet[1] & 0x7f == codec.pt && to.send((codec.clone(), packet[12..].to_vec())).is_err() {
            return;
        }
    }
}

/// One INVITE to place.
struct Leg<'a> {
    flow: Responder,
    uri: String,
    to: String,
    /// The `From` header, given a tag.
    from: &'a (dyn Fn(&str) -> String + Sync),
    extra: Vec<(&'static str, String)>,
    creds: Option<(String, String)>,
    /// Offer encrypted audio.
    secure: bool,
    /// How long to wait for any response.
    silent: Duration,
    who: Who,
}
