//! One call, from the first ring until everybody has hung up.
//!
//! A call is a **caller** being taken from destination to destination. Each destination either
//! ends the call or names the next one, so a menu can lead to a queue, which overflows to an
//! extension, whose voicemail answers — in any combination, and for any caller: one who has just
//! dialled, one a phone was rung for through the API, or one who has just been transferred.
//!
//! The call's task owns everything about it. Phones and the API reach it only through [`Event`]s,
//! so there is nothing to lock and no order things can happen in that it does not see.

use super::*;
use super::dial::{Placing, Rung, Target};
use super::dialog::PartyId;
use super::party::{Party, Who};
use super::routing::NoWayOut;
use crate::audio::AudioFormat;
use crate::control::dest::Dest;
use crate::control::identities::{Claim, IdentityError};
use crate::control::ringplan::{self, DialPlan, FinalAction, PlanOpts};
use crate::control::routing::Outcome;
use crate::media::MediaFact;
use crate::recorder::Recorder;
use crate::sip::codec::{AudioMedia, Codec};
use crate::sip::g711::{self, G711};
use crate::sip::ivr;
use crate::sip::g722;
use crate::sip::rtp::{self, HoldState, Leg, MohLoop, Relay};
use commos_core::common::Timestamp;
use commos_core::entities::call::{Direction, Quality};
use commos_core::entities::document::AuthMethod;
use std::collections::VecDeque;
use std::future::Future;

/// Something that happened to a call.
#[derive(Debug)]
pub(super) enum Event {
    /// A party hung up, or can no longer be reached.
    Gone(PartyId),
    /// The caller gave up before being answered.
    Cancelled(PartyId),
    /// A party put the call on hold, or took it off.
    Hold(PartyId, bool),
    /// A key pressed on a phone that sends them as messages.
    Digit(PartyId, char),
    /// A party is encrypting with a new key.
    Rekey(PartyId, [u8; srtp::KEY_SALT_LEN]),
    // From the API:
    Hangup,
    SetHold(bool),
    /// Take one party somewhere else and let the other go. `by` is the one letting go, if known.
    Transfer { to: Dest, by: Option<String> },
    /// Call somebody else and let them take part.
    Add(Dest),
    /// A party asked, from their phone, for the other to be connected to `to` instead of them.
    Refer { by: PartyId, to: Handover },
    /// Another call's party takes the place of `replacing` in this one.
    Join { replacing: PartyId, party: Box<Party> },
    /// Somebody at another phone takes the call, which is ringing or parked.
    PickUp(Box<Party>),
}

/// Who a party hands their call to.
#[derive(Debug)]
pub(super) enum Handover {
    /// A number they dialled.
    To(String),
    /// Whoever they are talking to in another call, in which they are this dialog.
    Into(Arc<Dialog>),
}

/// Where a call goes from here.
pub(super) enum Next {
    Go(Dest),
    /// A party hung up, or we are done. The outcome is what to record if it was never answered.
    End(Outcome),
    /// End it, telling a caller who has not been answered yet why.
    Refuse(u16, &'static str, Outcome),
    /// Somebody else has taken the caller's place, and wants what they wanted.
    Swap(Box<Party>),
    /// This call is over, and its caller is handed to another.
    Leave(Box<dyn FnOnce(Party) + Send>),
    /// Somebody has picked up the caller's call at another phone.
    Meet(Box<Party>),
}

/// How two people talking goes on, other than by ending.
enum Change {
    /// Somebody takes the caller's place.
    Caller(Box<Party>),
    Callee(Box<Party>),
    /// Somebody else is to take part.
    Add(Dest),
}

/// More destinations than any sensible configuration passes through; reached only by one that
/// goes round in circles.
const MAX_HOPS: u32 = 20;
/// How long an outside number rings when dialled directly. The far end's own voicemail normally
/// answers well before.
const OUTSIDE_RING: Duration = Duration::from_secs(120);

/// The events of one call, and what they mean whatever else is going on.
pub(super) struct Inbox {
    pub events: mpsc::UnboundedReceiver<Event>,
    /// Kept so the channel stays open, and to hand to parties who join.
    pub tx: mpsc::UnboundedSender<Event>,
    keys: mpsc::UnboundedSender<char>,
}

impl Inbox {
    /// Do something for `party`, unless the call ends or is taken elsewhere first.
    pub async fn during<T>(&mut self, party: PartyId, doing: impl Future<Output = T>) -> Result<T, Next> {
        tokio::pin!(doing);
        loop {
            tokio::select! {
                biased;
                ev = self.events.recv() => match ev {
                    Some(Event::Gone(p)) if p == party => return Err(Next::End(Outcome::Ended("BYE"))),
                    Some(Event::Cancelled(p)) if p == party => {
                        return Err(Next::Refuse(487, "Request Terminated", Outcome::Ended("CANCEL")));
                    }
                    Some(Event::Digit(p, key)) if p == party => {
                        let _ = self.keys.send(key);
                    }
                    Some(Event::Hangup) => {
                        return Err(Next::Refuse(480, "Temporarily Unavailable", Outcome::Ended("API")));
                    }
                    Some(Event::Transfer { to, by }) => return Err(Next::Go(to.put_there_by(by.unwrap_or_default()))),
                    Some(Event::Join { replacing, party: other }) if replacing == party => {
                        return Err(Next::Swap(other));
                    }
                    Some(Event::PickUp(other)) => return Err(Next::Meet(other)),
                    Some(_) => {}
                    None => return Err(Next::End(Outcome::Failed("INTERNAL"))),
                },
                done = &mut doing => return Ok(done),
            }
        }
    }
}

pub(super) struct Call {
    pub server: Arc<SipServer>,
    pub id: Uuid,
    /// The party being taken from place to place.
    pub caller: Party,
    pub inbox: Inbox,
    pub keys: mpsc::UnboundedReceiver<char>,
    /// The extension dialled last, whose mailbox takes a message.
    pub dialled: String,
    /// The extension whose doing it is that the call goes where it goes: who dialled, forwarded or
    /// transferred it. Empty if none.
    pub payer: String,
    pub via_did: Option<String>,
    /// Ask phones to answer by themselves.
    pub intercom: bool,
    /// It is we who called them.
    pub invited: bool,
    /// The caller has said who they are.
    identified: bool,
    recorder: Option<Recorder>,
    connected: bool,
}

/// Open a call's inbox and make it reachable. [`Call::run`] closes it.
pub(super) fn open(server: &SipServer, id: Uuid) -> (Inbox, mpsc::UnboundedReceiver<char>) {
    let (tx, events) = mpsc::unbounded_channel();
    let (keys, keys_rx) = mpsc::unbounded_channel();
    server.calls.lock().expect("calls").insert(id, tx.clone());
    (Inbox { events, tx, keys }, keys_rx)
}

impl Call {
    /// Start a call for somebody whose INVITE has just arrived. `inbound` is the number of ours that a
    /// carrier is delivering it to, and where that number's calls go.
    pub async fn incoming(server: Arc<SipServer>, mut caller: Party, from: String, to: String, inbound: Option<(String, String)>) {
        let dialled = user_part(&to).unwrap_or(to.trim_start_matches("sip:")).to_string();
        let (number, dest, is_did) = match inbound {
            Some((ours, dest)) => (ours, Dest::parse(&dest), true),
            None => {
                let dest = server.dialled(&dialled, &caller.who.number).await;
                let is_did = !caller.who.internal && !server.is_ours(&dialled).await;
                (dialled, dest, is_did)
            }
        };
        let direction = match &dest {
            Dest::External(_) if !is_did => Direction::Outbound,
            _ if is_did => Direction::Inbound,
            _ => Direction::Internal,
        };
        let allowed = if caller.who.internal {
            server.may_dial(&caller.who.number, &number, &dest).await
        } else {
            !server.is_blocked(&caller.who.number, &number).await
        };
        let emergency = matches!(&dest, Dest::External(n) if !is_did && server.is_emergency(n));
        let created = server.svc.routing.create_call(server.cfg.tenant, direction, from, to, emergency).await;
        let id = match created {
            Ok(c) => c.base.id,
            Err(e) => {
                tracing::error!(error = %e, "cannot record a new call; refusing it");
                caller.refuse(500, "Server Internal Error");
                return;
            }
        };
        let (inbox, keys) = open(&server, id);
        let via_did = (direction == Direction::Inbound).then(|| number.clone());
        let call = Call::new(server, id, caller, inbox, keys, number, via_did);
        if !allowed {
            tracing::info!(call_id = %id, number = %call.dialled, "call refused by a calling rule");
            tokio::spawn(call.turn_away());
            return;
        }
        call.rang().await;
        // Boxed: the state of every kind of destination together is large, and most of a call is
        // spent in one.
        tokio::spawn(Box::pin(call.run(dest)));
    }

    pub fn new(
        server: Arc<SipServer>,
        id: Uuid,
        caller: Party,
        inbox: Inbox,
        keys: mpsc::UnboundedReceiver<char>,
        dialled: String,
        via_did: Option<String>,
    ) -> Call {
        caller.dialog.attach(&inbox.tx);
        let payer = if caller.who.internal { caller.who.number.clone() } else { String::new() };
        Call { payer, server, id, caller, inbox, keys, dialled, via_did, intercom: false, invited: false, identified: false, recorder: None, connected: false }
    }

    async fn rang(&self) {
        let fact = MediaFact::Rang { tenant_id: self.server.cfg.tenant, call_id: self.id };
        if let Err(e) = self.server.svc.routing.apply_fact(fact).await {
            tracing::debug!(error = %e, call_id = %self.id, "recording that the call is ringing");
        }
    }

    /// End a call that is not allowed.
    async fn turn_away(mut self) {
        self.caller.refuse(403, "Forbidden");
        self.server.calls.lock().expect("calls").remove(&self.id);
        let refused = Outcome::Rejected("POLICY");
        if let Err(e) = self.server.svc.routing.finish(self.server.cfg.tenant, self.id, refused).await {
            tracing::warn!(error = %e, call_id = %self.id, "cannot record the end of a call");
        }
    }

    /// See the call through, starting with `dest`.
    pub async fn run(mut self, mut dest: Dest) {
        let mut hops = 0;
        let mut leave = None;
        let outcome = loop {
            tracing::info!(call_id = %self.id, ?dest, "call goes to");
            hops += 1;
            if hops > MAX_HOPS {
                tracing::error!(call_id = %self.id, "call is going round in circles; check forwarding and overflow settings");
                self.caller.refuse(482, "Loop Detected");
                break Outcome::Failed("LOOP");
            }
            let mut next = self.visit(dest.clone()).await;
            while let Next::Meet(party) = next {
                next = match self.meet(*party).await {
                    Some(next) => next,
                    None => Next::Go(dest.clone()),
                };
            }
            match next {
                Next::Meet(_) => {}
                Next::Go(next) => dest = next,
                Next::Swap(party) => {
                    // The one replaced is hung up on as they are dropped.
                    self.caller = *party;
                    self.caller.dialog.attach(&self.inbox.tx);
                }
                Next::End(outcome) => break outcome,
                Next::Leave(how) => {
                    leave = Some(how);
                    break Outcome::Ended("TRANSFER");
                }
                Next::Refuse(status, reason, outcome) => {
                    self.caller.refuse(status, reason);
                    break outcome;
                }
            }
        };
        let Call { server, id, caller, recorder, .. } = self;
        server.calls.lock().expect("calls").remove(&id);
        match leave {
            Some(how) => how(caller),
            None => drop(caller), // hangs up on whoever is left
        }
        drop(recorder); // finishes the recording
        tracing::info!(call_id = %id, ?outcome, "call over");
        if let Err(e) = server.svc.routing.finish(server.cfg.tenant, id, outcome).await {
            tracing::warn!(error = %e, call_id = %id, "cannot record the end of a call");
        }
    }

    async fn visit(&mut self, dest: Dest) -> Next {
        let done = match dest {
            Dest::Extension(n) => return self.extension(n).await,
            Dest::External(n) => return self.external(n).await,
            Dest::RingGroup(id) => return self.ring_group(id).await,
            Dest::Queue(id) => return self.queue(id).await,
            Dest::Ivr(id) => return self.menu(id).await,
            Dest::Flow(id) => return self.flow(id).await,
            Dest::Code(code) => return self.feature(code).await,
            Dest::Park { place, by } => return self.park(place, by).await,
            Dest::Voicemail(mailbox) => self.take_message(mailbox).await,
            Dest::Mailbox(mailbox) => self.hear_messages(mailbox).await,
            Dest::Declined(n) => return self.declined(n).await,
            Dest::Conference(id) => return self.conference(id).await,
            Dest::Echo => self.echo().await,
            Dest::Hangup => Ok(()),
        };
        done.err().unwrap_or(Next::Refuse(603, "Decline", Outcome::Ended("NORMAL")))
    }

    // --- ringing -----------------------------------------------------------------------------

    async fn extension(&mut self, number: String) -> Next {
        self.dialled = number.clone();
        let mut table = self.server.svc.table.get().await;
        if !self.server.is_ours(&number).await {
            table = self.server.svc.table.get_after_miss().await;
        }
        let quiet = table.quiet.contains(&number);
        let registered = !quiet && !self.server.phones(&number).await.is_empty();
        let opts = self.plan_opts();
        if let Some(rules) = table.forwardings.get(&number) {
            self.payer = number.clone();
            return self.follow(ringplan::plan_with_forwarding(&number, registered, rules, &opts)).await;
        }
        match table.extensions.get(&number).map(|d| Dest::parse(d)) {
            // An extension can stand for anything: a queue, a menu, an outside number…
            Some(Dest::Extension(user)) if user != number && !registered && !quiet && self.server.is_ours(&user).await => {
                return Next::Go(Dest::Extension(user));
            }
            Some(Dest::Extension(_)) => {}
            Some(other) => return Next::Go(other),
            None if registered => {}
            None => {
                tracing::info!(call_id = %self.id, %number, "nobody has this number");
                return self.unobtainable(404, "Not Found", Outcome::Failed("UNALLOCATED_NUMBER")).await;
            }
        }
        self.follow(ringplan::plan_direct(&number, registered, &opts)).await
    }

    async fn ring_group(&mut self, id: Uuid) -> Next {
        let group = match self.server.svc.store.get_ring_group(self.server.cfg.tenant, id).await {
            Ok(Some(g)) => g,
            other => {
                tracing::error!(call_id = %self.id, %id, error = ?other.err(), "ring group not found");
                return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_GROUP")).await;
            }
        };
        let turn = self.server.rotation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let plan = ringplan::plan_ring_group(&self.dialled, &group, &self.plan_opts(), turn);
        self.follow(plan).await
    }

    fn plan_opts(&self) -> PlanOpts {
        PlanOpts {
            default_ring_seconds: self.server.cfg.no_answer.as_secs() as u32,
            voicemail_enabled: self.server.cfg.voicemail_enabled,
        }
    }

    /// Carry out a ring plan: each stage in turn until somebody answers, then the final action.
    async fn follow(&mut self, plan: DialPlan) -> Next {
        let direct = plan.stages.len() == 1 && plan.stages[0].label == "direct";
        let mut stages: VecDeque<_> = plan.stages.into();
        let mut if_busy = plan.if_busy;
        while let Some(stage) = stages.pop_front() {
            let turned_down = std::mem::take(&mut if_busy);
            let mut targets = Vec::new();
            for contact in &stage.contacts {
                targets.extend(self.server.targets(&Dest::parse(contact), &self.payer).await);
            }
            if targets.is_empty() {
                continue;
            }
            let ring = Duration::from_secs(stage.ring_seconds as u64);
            let rung = match self.ring(targets, ring).await {
                Ok(r) => r,
                Err(next) => return next,
            };
            match rung {
                Rung::Answered(callee) => return self.talk(*callee).await,
                Rung::Declined(code) if direct => {
                    return match self.server.cfg.on_decline {
                        OnDecline::Announce => Next::Go(Dest::Declined(self.dialled.clone())),
                        OnDecline::Voicemail if self.server.cfg.voicemail_enabled => {
                            Next::Go(Dest::Voicemail(Some(self.dialled.clone())))
                        }
                        _ => {
                            let (reason, outcome) = match code {
                                486 | 600 => ("Busy Here", Outcome::Busy),
                                _ => ("Decline", Outcome::Rejected("DECLINED")),
                            };
                            self.unobtainable(code, reason, outcome).await
                        }
                    };
                }
                Rung::Declined(_) if !turned_down.is_empty() => stages = turned_down.into(),
                _ => {}
            }
        }
        match plan.final_action {
            FinalAction::Voicemail(n) => Next::Go(Dest::Voicemail(Some(n))),
            FinalAction::Redirect(to) => Next::Go(Dest::parse(&to)),
            FinalAction::Hangup => {
                self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await
            }
        }
    }

    /// Have the caller say who they are, with their PIN. Three tries.
    async fn identify(&mut self) -> Result<bool, Next> {
        let from = self.caller.who.number.clone();
        if !self.caller.who.internal {
            tracing::info!(call_id = %self.id, "nobody of ours is on the line to say who they are");
            return Ok(false);
        }
        let g = self.answer().await?;
        let ask = self.prompt("agent-pass", g).await.unwrap_or_else(|| g711::beep(400, g));
        let wrong = self.prompt("pin-invalid", g).await.unwrap_or_else(|| g711::busy_tone(g)[..8000].to_vec());
        let tenant = self.server.cfg.tenant;
        for _ in 0..3 {
            let pin = self.ask_number(&ask).await?.unwrap_or_default();
            let claim = Claim {
                method: AuthMethod::Pin,
                user: None,
                device: None,
                pin,
                from: format!("extension {from}"),
                lasting: Duration::from_secs(60),
            };
            match self.server.svc.identities.authenticate(tenant, claim).await {
                Ok(who) => {
                    tracing::info!(call_id = %self.id, user = %who.user_id, "they said who they are");
                    if let Err(e) = self.server.svc.routing.identified(tenant, self.id, who.base.id).await {
                        tracing::error!(error = %e, call_id = %self.id, "cannot record who is calling");
                        return Ok(false);
                    }
                    self.identified = true;
                    return Ok(true);
                }
                Err(IdentityError::Wait(_)) => break,
                Err(e) => tracing::info!(error = %e, call_id = %self.id, "PIN not accepted"),
            }
            self.play(&wrong).await?;
        }
        Ok(false)
    }

    async fn external(&mut self, number: String) -> Next {
        let mut way = self.server.way_out(&number, &self.payer, self.identified).await;
        if matches!(way, Err(NoWayOut::WhoIsIt)) {
            match self.identify().await {
                Ok(true) => way = self.server.way_out(&number, &self.payer, true).await,
                Ok(false) => {}
                Err(next) => return next,
            }
        }
        let (gateways, number) = match way {
            Ok(way) => way,
            Err(NoWayOut::WhoIsIt) => {
                return self.unobtainable(403, "Forbidden", Outcome::Rejected("NOT_IDENTIFIED")).await;
            }
            Err(NoWayOut::Denied) => {
                return self.unobtainable(403, "Forbidden", Outcome::Rejected("POLICY")).await;
            }
            Err(NoWayOut::NotANumber) => {
                return self.unobtainable(404, "Not Found", Outcome::Failed("INVALID_NUMBER")).await;
            }
            Err(NoWayOut::NoTrunk) => {
                return self.unobtainable(503, "Service Unavailable", Outcome::Failed("NO_TRUNK")).await;
            }
        };
        match self.ring(vec![Target::Trunk { gateways, number }], OUTSIDE_RING).await {
            Err(next) => next,
            Ok(Rung::Answered(callee)) => self.talk(*callee).await,
            Ok(Rung::Declined(code)) => self.unobtainable(code, "Busy Here", Outcome::Busy).await,
            Ok(Rung::NoAnswer) => {
                self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await
            }
            // Their problem with us (bad credentials, say) is not the caller's to fix.
            Ok(Rung::Failed(401 | 407 | 408)) => {
                self.unobtainable(503, "Service Unavailable", Outcome::Failed("TRUNK_UNAVAILABLE")).await
            }
            Ok(Rung::Failed(code)) => {
                self.unobtainable(code, "Call Failed", Outcome::Failed("REFUSED_BY_CARRIER")).await
            }
        }
    }

    /// Ring some targets while the caller hears ringing.
    pub async fn ring(&mut self, targets: Vec<Target>, ring: Duration) -> Result<Rung, Next> {
        self.caller.ring().await;
        let tone = match self.caller.g711() {
            _ if !self.caller.is_up() => (0, Vec::new()), // their own phone plays it
            Some(g) => (g.payload_type(), g711::ringback(g)),
            None if self.caller.codec.name == "G722" => (self.caller.codec.pt, g722::from_ulaw(&g711::ringback(G711::Ulaw))),
            None => (0, Vec::new()), // we cannot
        };
        self.ring_while(targets, ring, tone, &mut 0).await
    }

    /// Ring some targets while the caller hears `sound` (its payload type and audio, looped).
    pub async fn ring_while(
        &mut self,
        targets: Vec<Target>,
        ring: Duration,
        (pt, sound): (u8, impl AsRef<[u8]>),
        pos: &mut usize,
    ) -> Result<Rung, Next> {
        // A carrier may have something to say before the call is answered: its own ringing, or that
        // the number does not exist.
        let (early, mut said) = mpsc::unbounded_channel();
        let alone = matches!(targets[..], [Target::Trunk { .. }]);
        let placing = Placing {
            call_id: self.id,
            from: self.caller.who.clone(),
            via_did: self.via_did.clone(),
            offer: self.what_caller_hears(),
            early: alone.then_some(early),
            intercom: self.intercom,
        };
        let me = self.caller.dialog.id;
        let caller = &mut self.caller;
        let ringing = async {
            let entertain = async {
                let (codec, mut audio) = tokio::select! {
                    Some(s) = said.recv() => s,
                    _ = async {
                        if caller.is_up() {
                            ivr::play_loop(&mut caller.media, pt, sound.as_ref(), pos).await;
                        }
                        std::future::pending::<()>().await
                    } => unreachable!("never finishes"),
                };
                if !caller.is_up() {
                    caller.hear_early(&codec).await;
                }
                if !caller.is_up() || caller.codec.name == codec.name {
                    let pt = if caller.is_up() { caller.codec.pt } else { codec.pt };
                    let mut first = true;
                    let mut buf = [0u8; crate::sip::leg::MAX_RTP];
                    loop {
                        caller.media.send_audio(pt, &audio, first).await;
                        first = false;
                        let next = loop {
                            tokio::select! {
                                biased;
                                s = said.recv() => break s,
                                // Nobody to pass it on to yet, but a browser has things to ask.
                                r = caller.media.recv(&mut buf) => if r.is_err() { break None },
                            }
                        };
                        match next {
                            Some((_, next)) => audio = next,
                            None => break,
                        }
                    }
                }
                std::future::pending::<()>().await
            };
            tokio::select! {
                r = self.server.ring_all(targets, &placing, ring) => r,
                _ = entertain => unreachable!("never finishes"),
            }
        };
        self.inbox.during(me, ringing).await
    }

    /// The codecs to offer whoever we call. Audio passes through untouched, so they have to be ones
    /// the caller has; but an answered caller can be asked to change, if need be.
    fn what_caller_hears(&self) -> AudioMedia {
        if !self.caller.is_up() {
            return self.caller.offer.clone();
        }
        let common = [Codec::g711(G711::Ulaw), Codec::g711(G711::Alaw)];
        let codecs: Vec<Codec> = std::iter::once(self.caller.codec.clone())
            .chain(common.into_iter().filter(|c| c.name != self.caller.codec.name))
            .collect();
        AudioMedia::of(&codecs, self.caller.te_pt)
    }

    /// The call cannot go where it was sent. A caller still waiting is told why by their phone; one
    /// already connected hears a tone.
    pub async fn unobtainable(&mut self, status: u16, reason: &'static str, outcome: Outcome) -> Next {
        if let Some(g) = self.caller.is_up().then(|| self.caller.g711()).flatten() {
            if let Err(next) = self.play(&g711::busy_tone(g)).await {
                return next;
            }
        }
        Next::Refuse(status, reason, outcome)
    }

    // --- talking -----------------------------------------------------------------------------

    /// Connect the caller to `callee` until one of them hangs up or is taken elsewhere.
    pub async fn talk(&mut self, mut callee: Party) -> Next {
        let with = callee.who.number.clone();
        loop {
            let talked = self.talk_with(&mut callee).await;
            self.server.note_talking(self.id, &[]);
            match talked {
                Ok(next) => {
                    self.report_talk(&with, &callee).await;
                    return next;
                }
                Err(Change::Caller(party)) => self.caller = *party,
                Err(Change::Callee(party)) => callee = *party,
                Err(Change::Add(to)) => {
                    self.report_talk(&with, &callee).await;
                    return Box::pin(self.together(callee, to)).await;
                }
            }
        }
    }

    /// Returns what to do next, or with whom to go on.
    async fn talk_with(&mut self, callee: &mut Party) -> Result<Next, Change> {
        if self.caller.is_up() {
            if self.caller.codec.name != callee.codec.name
                && !self.caller.change_codec(std::slice::from_ref(&callee.codec)).await
                && !callee.change_codec(std::slice::from_ref(&self.caller.codec)).await
            {
                tracing::warn!(call_id = %self.id, a = %self.caller.codec.name, b = %callee.codec.name,
                    "the parties have no codec in common");
                return Ok(self.unobtainable(488, "Not Acceptable Here", Outcome::Failed("NO_COMMON_CODEC")).await);
            }
        } else {
            self.caller.answer(callee.codec.clone(), callee.te_pt).await;
        }
        self.caller.dialog.attach(&self.inbox.tx);
        callee.dialog.attach(&self.inbox.tx);
        self.server.note_talking(self.id, &[&self.caller.who.number, &callee.who.number]);
        self.connected().await;
        tracing::info!(call_id = %self.id, codec = %callee.codec.name, with = %callee.who.number, "connected");

        let tape = self.recording(&callee.codec).map(|r| rtp::Tape::new(r, G711::from_name(&callee.codec.name)));
        let mut relay = Relay::new(tape, self.hold_music(&callee.codec));
        // Who has whom on hold.
        let (mut by_caller, mut by_callee, mut by_api) = (false, false, false);
        loop {
            let (a, b) = (self.caller.dialog.id, callee.dialog.id);
            let ev = tokio::select! {
                biased;
                ev = self.inbox.events.recv() => ev,
                // Ends only if a socket fails.
                _ = relay.run(&mut self.caller.media, &mut callee.media) => {
                    tracing::error!(call_id = %self.id, "lost a call's audio socket");
                    Some(Event::Hangup)
                }
            };
            match ev {
                Some(Event::Gone(p) | Event::Cancelled(p)) if p == a || p == b => {
                    return Ok(Next::End(Outcome::Ended("BYE")));
                }
                None | Some(Event::Hangup) => return Ok(Next::End(Outcome::Ended("API"))),
                Some(Event::Digit(p, key)) => {
                    let other = if p == a { &callee.dialog } else { &self.caller.dialog };
                    self.server.pass_on_key(other, key);
                }
                Some(Event::Rekey(p, key)) => {
                    let media = if p == a { &mut self.caller.media } else { &mut callee.media };
                    if let Some(s) = &mut media.srtp {
                        s.inbound.rekey(&key);
                    }
                }
                Some(Event::Hold(p, on)) => {
                    let mine = if p == a { &mut by_caller } else { &mut by_callee };
                    if std::mem::replace(mine, on) != on {
                        let held = by_caller || by_callee || by_api;
                        self.note_hold(held).await;
                    }
                }
                Some(Event::SetHold(on)) => by_api = on,
                Some(Event::Transfer { to, by }) => {
                    let keep_callee = match by.as_deref() {
                        Some(n) if n == self.caller.who.number => true,
                        Some(n) if n == callee.who.number => false,
                        // The usual case: one of ours passing on somebody outside.
                        _ => self.caller.who.internal && !callee.who.internal,
                    };
                    let gone = if keep_callee { &self.caller.who } else { &callee.who };
                    let to = to.put_there_by(gone.number.clone());
                    if keep_callee {
                        self.keep_callee(callee);
                    }
                    if by_caller || by_callee || by_api {
                        self.note_hold(false).await;
                    }
                    // Returning drops the one letting go, which hangs up on them.
                    return Ok(Next::Go(to));
                }
                Some(Event::Refer { by, to }) if by == a || by == b => {
                    if matches!(&to, Handover::Into(d) if d.id == a || d.id == b || d.is_gone()) {
                        continue;
                    }
                    if by == a {
                        self.keep_callee(callee);
                    }
                    if by_caller || by_callee || by_api {
                        self.note_hold(false).await;
                    }
                    return Ok(self.hand_over(callee, to).await);
                }
                Some(Event::Join { replacing, party }) if replacing == a || replacing == b => {
                    if by_caller || by_callee || by_api {
                        self.note_hold(false).await;
                    }
                    return Err(if replacing == a { Change::Caller(party) } else { Change::Callee(party) });
                }
                Some(Event::Add(to)) => {
                    if self.can_mix(callee).await {
                        if by_caller || by_callee || by_api {
                            self.note_hold(false).await;
                        }
                        return Err(Change::Add(to));
                    }
                    tracing::warn!(call_id = %self.id, "cannot add anybody: a phone here has only sound we cannot mix");
                }
                Some(_) => {}
            }
            relay.hold = match (by_caller, by_callee, by_api) {
                (false, false, false) => HoldState::Active,
                (true, false, false) => HoldState::Held(Leg::A),
                (false, true, false) => HoldState::Held(Leg::B),
                _ => HoldState::Both,
            };
        }
    }

    /// Report who picked up and how well the two of them could be heard, going by the worse. Done by the time this
    /// returns: the end of the call is recorded next, and must not get in the way of it.
    async fn report_talk(&self, with: &str, callee: &Party) {
        let sides = [self.caller.media.quality.heard(), callee.media.quality.heard()];
        let heard = sides.into_iter().flatten().reduce(|a, b| a.worse(b));
        let round = |x: f64| (x * 100.0).round() / 100.0;
        let quality = heard.map(|h| Quality {
            mos: round(h.mos()),
            jitter_ms: round(h.jitter_ms),
            packet_loss: round(h.loss),
        });
        if let Err(e) = self.server.svc.routing.talked(self.server.cfg.tenant, self.id, with, quality).await {
            tracing::debug!(error = %e, call_id = %self.id, "cannot record who talked");
        }
    }

    /// The callee stays on the call, as the caller now; `callee` becomes whoever leaves.
    fn keep_callee(&mut self, callee: &mut Party) {
        std::mem::swap(&mut self.caller, callee);
        self.via_did = None;
    }

    pub async fn note_hold(&self, held: bool) {
        let r = self.server.svc.routing.held_by_phone(self.server.cfg.tenant, self.id, held).await;
        if let Err(e) = r {
            tracing::debug!(error = %e, call_id = %self.id, "recording hold");
        }
    }

    /// The call is answered: by a person, or by us. Only the first time counts.
    pub async fn connected(&mut self) {
        if std::mem::replace(&mut self.connected, true) {
            return;
        }
        let fact = MediaFact::Answered {
            tenant_id: self.server.cfg.tenant,
            call_id: self.id,
            answered_at: Timestamp::now(),
        };
        if let Err(e) = self.server.svc.routing.apply_fact(fact).await {
            tracing::debug!(error = %e, call_id = %self.id, "recording that the call was answered");
        }
    }

    /// The call's recording, if calls are recorded. One recording holds one kind of audio, so it
    /// ends if a transfer changes the codec.
    pub fn recording(&mut self, codec: &Codec) -> Option<Recorder> {
        if !self.server.cfg.record_calls {
            return None;
        }
        let format = AudioFormat::from_codec(&codec.name);
        if self.recorder.is_none() {
            let r = self.server.svc.recordings.recorder(self.server.cfg.tenant, self.id)?;
            r.set_format(format);
            self.recorder = Some(r);
        }
        self.recorder.clone().filter(|r| r.format() == format)
    }

    fn hold_music(&self, codec: &Codec) -> Option<MohLoop> {
        let audio = self.server.cfg.music_on_hold.then(|| self.server.svc.moh.for_call(codec))??;
        Some(MohLoop { audio, payload_type: codec.pt })
    }

    // --- things we say ourselves -------------------------------------------------------------

    /// Answer the caller ourselves, in a format we can speak.
    pub async fn answer(&mut self) -> Result<G711, Next> {
        let Some(g) = self.caller.answer_for_us().await else {
            tracing::warn!(call_id = %self.id, "the caller supports neither G.711 μ-law nor A-law");
            return Err(Next::Refuse(488, "Not Acceptable Here", Outcome::Failed("NO_COMMON_CODEC")));
        };
        self.connected().await;
        Ok(g)
    }

    /// Play audio (already in the caller's codec) to the end.
    pub async fn play(&mut self, audio: &[u8]) -> Result<(), Next> {
        let (me, pt) = (self.caller.dialog.id, self.caller.codec.pt);
        self.inbox.during(me, ivr::play(&mut self.caller.media, pt, audio)).await
    }

    /// Play `prompt` and wait for a key, for up to `timeout` after it ends.
    pub async fn ask(&mut self, prompt: &[u8], timeout: Duration) -> Result<Option<char>, Next> {
        let (me, pt, te) = (self.caller.dialog.id, self.caller.codec.pt, self.caller.te_pt);
        let asking = ivr::play_and_collect(&mut self.caller.media, prompt, pt, te, timeout, &mut self.keys);
        self.inbox.during(me, asking).await
    }

    /// An installed prompt, in the caller's codec.
    pub async fn prompt(&self, name: &str, g: G711) -> Option<Vec<u8>> {
        let path = format!("{}/en/{}.ulaw", self.server.cfg.sounds_dir, name);
        match tokio::fs::read(&path).await {
            Ok(bytes) if !bytes.is_empty() => Some(g711::transcode_ulaw(&bytes, g)),
            _ => None,
        }
    }

    /// The echo test: the caller hears themselves.
    async fn echo(&mut self) -> Result<(), Next> {
        if !self.caller.is_up() {
            let (codec, te) = (self.caller.codec.clone(), self.caller.te_pt);
            self.caller.answer(codec, te).await;
        }
        self.connected().await;
        let rec = self.recording(&self.caller.codec.clone());
        let me = self.caller.dialog.id;
        self.inbox.during(me, rtp::echo(&mut self.caller.media, rec.as_ref())).await
    }
}

impl SipServer {
    /// Pass a key pressed on one phone to the other party.
    fn pass_on_key(self: &Arc<Self>, to: &Arc<Dialog>, key: char) {
        let (server, to) = (self.clone(), to.clone());
        tokio::spawn(async move {
            let body = format!("Signal={key}\r\nDuration=160\r\n");
            server.request_in(&to, "INFO", &[], Some(("application/dtmf-relay", &body))).await;
        });
    }
}

/// For logs and tests.
impl std::fmt::Debug for Party {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Who { number, .. } = &self.who;
        write!(f, "Party({number})")
    }
}
