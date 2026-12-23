//! More than two people on one call: somebody is added while two are talking.
//!
//! From then on everybody hears a mix, as in a conference room, but it is still the same call: it has
//! one record, and is over when only one of them is left.

use super::call::{Call, Event, Next};
use super::dial::{Placing, Rung};
use super::dialog::PartyId;
use super::party::{common_offer, Party};
use super::*;
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use crate::sip::codec::Codec;
use crate::sip::conference::{Guest, Seat, Setup};
use crate::sip::g711::G711;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

/// Everybody but the caller, each looked after by a task of their own.
#[derive(Default)]
struct Others {
    /// Letting go of the last ends their task.
    here: Vec<(PartyId, String, oneshot::Sender<()>)>,
    tasks: JoinSet<(Party, Seat)>,
}

impl Others {
    fn sit(&mut self, mut party: Party, mut seat: Seat) {
        let (leave, left) = oneshot::channel();
        self.here.push((party.dialog.id, party.who.number.clone(), leave));
        self.tasks.spawn(async move {
            let (g, pt) = (party.g711().unwrap_or(G711::Ulaw), party.codec.pt);
            tokio::select! {
                _ = seat.sit(&mut party.media, g, pt) => {}
                _ = left => {}
            }
            (party, seat)
        });
    }

    /// Let somebody go. They are hung up on as their task ends.
    fn forget(&mut self, who: PartyId) -> bool {
        let before = self.here.len();
        self.here.retain(|(p, ..)| *p != who);
        self.here.len() < before
    }

    /// Take the first of them back.
    async fn take(&mut self) -> Option<(Party, Seat)> {
        while !self.here.is_empty() {
            let (who, ..) = self.here.remove(0);
            while let Some(done) = self.tasks.join_next().await {
                match done {
                    Ok((party, seat)) if party.dialog.id == who => return Some((party, seat)),
                    Ok((party, _)) => drop(self.forget(party.dialog.id)),
                    Err(_) => {}
                }
            }
        }
        None
    }
}

impl Call {
    /// Whether both can be heard in a mix, which is made in G.711. Asks their phones to change to that.
    pub(super) async fn can_mix(&mut self, callee: &mut Party) -> bool {
        let common = [Codec::g711(G711::Ulaw), Codec::g711(G711::Alaw)];
        let before = self.caller.codec.clone();
        if self.caller.g711().is_none() && !self.caller.change_codec(&common).await {
            return false;
        }
        if callee.g711().is_some() || callee.change_codec(&common).await {
            return true;
        }
        self.caller.change_codec(&[before]).await;
        false
    }

    fn take_seat(&self, party: &Party, setup: impl FnOnce() -> Setup) -> Seat {
        let who = &party.who;
        let guest = Guest { call_id: self.id, number: who.number.clone(), name: who.name.clone(), internal: who.internal };
        self.server.svc.routing.rooms.enter(self.id, guest, false, setup).0
    }

    /// Call `first`, and let everybody talk to each other until only one of them is left.
    pub(super) async fn together(&mut self, callee: Party, first: Dest) -> Next {
        let recorder = self.recording(&Codec::g711(G711::Ulaw));
        let setup = Setup { music: Arc::default(), recorder, announce: true };
        let mut seat = self.take_seat(&self.caller, || setup);
        let mut others = Others::default();
        let theirs = self.take_seat(&callee, Setup::default);
        // An extension of ours pays, whoever began the call.
        if self.payer.is_empty() && callee.who.internal {
            self.payer = callee.who.number.clone();
        }
        others.sit(callee, theirs);
        let mut ringing = JoinSet::new();
        self.ring_another(first, &mut ringing).await;
        let next = loop {
            let mut who = vec![self.caller.who.number.as_str()];
            who.extend(others.here.iter().map(|(_, n, _)| n.as_str()));
            self.server.note_talking(self.id, &who);
            if others.here.is_empty() && ringing.is_empty() {
                break Next::End(Outcome::Ended("BYE"));
            }
            let me = self.caller.dialog.id;
            let (g, pt) = (self.caller.g711().unwrap_or(G711::Ulaw), self.caller.codec.pt);
            let ev = tokio::select! {
                biased;
                ev = self.inbox.events.recv() => ev,
                Some(rung) = ringing.join_next() => {
                    match rung {
                        Ok(Rung::Answered(party)) if party.g711().is_some() => {
                            tracing::info!(call_id = %self.id, who = %party.who.number, "added to a call");
                            party.dialog.attach(&self.inbox.tx);
                            // If they hung up before that, nobody will say so.
                            if !party.dialog.is_gone() {
                                let seat = self.take_seat(&party, Setup::default);
                                others.sit(*party, seat);
                            }
                        }
                        _ => tracing::info!(call_id = %self.id, "whoever was to be added did not answer"),
                    }
                    continue;
                }
                Some(done) = others.tasks.join_next() => {
                    if let Ok((party, _)) = done {
                        others.forget(party.dialog.id);
                    }
                    continue;
                }
                // Ends only if a socket fails.
                _ = seat.sit(&mut self.caller.media, g, pt) => Some(Event::Gone(me)),
            };
            match ev {
                Some(Event::Gone(p) | Event::Cancelled(p)) if p == me => match others.take().await {
                    Some((party, theirs)) => (self.caller, seat) = (party, theirs),
                    None => break Next::End(Outcome::Ended("BYE")),
                },
                Some(Event::Gone(p)) => drop(others.forget(p)),
                None | Some(Event::Hangup) => break Next::End(Outcome::Ended("API")),
                Some(Event::Add(to)) => self.ring_another(to, &mut ringing).await,
                // Somebody hands their place to whoever they had called.
                Some(Event::Join { replacing, mut party }) => {
                    if party.answer_for_us().await.is_none() {
                        continue;
                    }
                    party.dialog.attach(&self.inbox.tx);
                    let theirs = self.take_seat(&party, Setup::default);
                    if replacing == me {
                        (self.caller, seat) = (*party, theirs);
                    } else if others.forget(replacing) {
                        others.sit(*party, theirs);
                    }
                }
                // There is nobody to play music to: the others go on talking.
                Some(Event::SetHold(true)) => self.note_hold(false).await,
                Some(_) => {}
            }
        };
        self.server.note_talking(self.id, &[]);
        next
    }

    async fn ring_another(&self, to: Dest, ringing: &mut JoinSet<Rung>) {
        let targets = self.server.targets(&to, &self.payer).await;
        if targets.is_empty() {
            tracing::info!(call_id = %self.id, ?to, "cannot be added to a call: not connected, or not allowed");
            return;
        }
        let placing = Placing {
            call_id: self.id,
            from: self.caller.who.clone(),
            via_did: self.via_did.clone(),
            offer: common_offer(),
            early: None,
            intercom: false,
        };
        let (server, ring) = (self.server.clone(), self.server.cfg.no_answer);
        ringing.spawn(async move { server.ring_all(targets, &placing, ring).await });
    }
}
