//! Conference rooms, and speaking to a whole group through their phones.

use super::*;
use super::call::{Call, Event, Next};
use super::dial::{Placing, Rung, Target};
use super::party::common_offer;
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use crate::sip::conference::{Guest, Setup};
use crate::sip::g711::{self, G711};
use crate::sip::ivr;
use commos_core::events::platform::{ConferenceEnded, ConferenceStarted};
use std::collections::HashSet;
use tokio::task::JoinSet;

/// How long a phone that does not answer an announcement by itself rings.
const PAGE_RING: Duration = Duration::from_secs(15);

impl Call {
    fn guest(&self) -> Guest {
        let who = &self.caller.who;
        Guest { call_id: self.id, number: who.number.clone(), name: who.name.clone(), internal: who.internal }
    }

    pub(super) async fn conference(&mut self, id: Uuid) -> Next {
        let table = self.server.svc.table.get().await;
        let Some(pin) = table.conferences.get(&id) else {
            tracing::warn!(call_id = %self.id, conference = %id, "no such conference");
            return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_CONFERENCE")).await;
        };
        let g = match self.answer().await {
            Ok(g) => g,
            Err(next) => return next,
        };
        if let Some(pin) = pin.as_ref().filter(|_| !self.caller.who.internal && !self.invited) {
            match self.knows(pin, g).await {
                Ok(true) => {}
                Ok(false) => return Next::End(Outcome::Rejected("WRONG_PIN")),
                Err(next) => return next,
            }
        }
        let (tenant, routing) = (self.server.cfg.tenant, self.server.svc.routing.clone());
        let setup = || Setup {
            music: match self.server.cfg.music_on_hold {
                true => self.server.svc.moh.for_codec(G711::Ulaw),
                false => Arc::default(),
            },
            recorder: self.server.cfg.record_calls.then(|| self.server.svc.recordings.recorder(tenant, self.id)).flatten(),
            announce: true,
        };
        let (mut seat, opened) = routing.rooms.enter(id, self.guest(), false, setup);
        tracing::info!(call_id = %self.id, conference = %id, who = %self.caller.who.number, "joined a conference");
        if opened {
            if let Err(e) = routing.note(tenant, ConferenceStarted { conference_id: id }).await {
                tracing::warn!(error = %e, conference = %id, "cannot record the start of a conference");
            }
        }
        let (me, pt) = (self.caller.dialog.id, self.caller.codec.pt);
        let took = self.inbox.during(me, seat.sit(&mut self.caller.media, g, pt)).await;
        if let Some(lasted) = seat.leave() {
            let ended = ConferenceEnded { conference_id: id, duration_ms: lasted.as_millis() as u64 };
            if let Err(e) = routing.note(tenant, ended).await {
                tracing::warn!(error = %e, conference = %id, "cannot record the end of a conference");
            }
        }
        took.err().unwrap_or(Next::End(Outcome::Ended("NORMAL")))
    }

    /// Ask for the PIN, three times at most.
    async fn knows(&mut self, pin: &str, g: G711) -> Result<bool, Next> {
        let ask = self.prompt("conf-getpin", g).await.unwrap_or_else(|| g711::beep(400, g));
        let wrong = self.prompt("conf-invalidpin", g).await.unwrap_or_else(|| g711::busy_tone(g));
        for _ in 0..3 {
            if self.ask_number(&ask).await?.as_deref() == Some(pin) {
                return Ok(true);
            }
            self.play(&wrong).await?;
        }
        Ok(false)
    }

    /// Speak to everybody in a group at once, through their loudspeakers. They only listen.
    pub(super) async fn page(&mut self, number: &str) -> Next {
        let me = self.caller.who.number.clone();
        self.dialled = number.into();
        if !self.server.may_dial(&me, number, &Dest::Echo).await {
            return self.unobtainable(403, "Forbidden", Outcome::Rejected("POLICY")).await;
        }
        let table = self.server.svc.table.get().await;
        let members = match table.extensions.get(number).map(|d| Dest::parse(d)) {
            Some(Dest::RingGroup(id)) => {
                let group = self.server.svc.store.get_ring_group(self.server.cfg.tenant, id).await;
                group.ok().flatten().map(|g| g.members)
            }
            _ => None,
        };
        let Some(members) = members else {
            return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_GROUP")).await;
        };
        let mut phones = Vec::new();
        let mut seen = HashSet::from([me]);
        for m in &members {
            let Dest::Extension(n) = Dest::parse(m) else { continue };
            if seen.insert(n.clone()) && !table.quiet.contains(&n) {
                let theirs = self.server.phones(&n).await;
                phones.extend(theirs.into_iter().filter(|p| !self.server.on_a_call(p.user())));
            }
        }
        if phones.is_empty() {
            return self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await;
        }
        let g = match self.answer().await {
            Ok(g) => g,
            Err(next) => return next,
        };
        tracing::info!(call_id = %self.id, group = %number, phones = phones.len(), "speaking to a group");
        let rooms = self.server.svc.routing.rooms.clone();
        let (mut seat, _) = rooms.enter(self.id, self.guest(), false, Setup::default);
        // Dropped, and so hung up on, when the speaker is done.
        let mut listening = JoinSet::new();
        for phone in phones {
            let (server, rooms, id) = (self.server.clone(), rooms.clone(), self.id);
            let from = self.caller.who.clone();
            listening.spawn(async move {
                let placing = Placing { call_id: id, from, via_did: None, offer: common_offer(), early: None, intercom: true };
                let rung = server.ring_all(vec![Target::Phone(phone)], &placing, PAGE_RING).await;
                let Rung::Answered(mut party) = rung else { return };
                let Some(g) = party.g711() else { return };
                let (tx, mut events) = mpsc::unbounded_channel();
                party.dialog.attach(&tx);
                let guest = Guest { call_id: id, number: party.who.number.clone(), name: None, internal: true };
                let (mut seat, _) = rooms.enter(id, guest, true, Setup::default);
                let (pt, me) = (party.codec.pt, party.dialog.id);
                let gone = async {
                    while let Some(e) = events.recv().await {
                        if matches!(e, Event::Gone(p) if p == me) {
                            return;
                        }
                    }
                };
                tokio::select! {
                    _ = seat.sit(&mut party.media, g, pt) => {}
                    _ = gone => {}
                }
            });
        }
        let (me, pt) = (self.caller.dialog.id, self.caller.codec.pt);
        let said = async {
            ivr::play(&mut self.caller.media, pt, &g711::beep(200, g)).await;
            seat.sit(&mut self.caller.media, g, pt).await;
        };
        let done = self.inbox.during(me, said).await;
        done.err().unwrap_or(Next::End(Outcome::Ended("NORMAL")))
    }
}
