//! Parking calls, taking over a call that rings at another phone or is parked, and the intercom.

use super::*;
use super::call::{Call, Event, Next};
use super::dial::{Rung, Target};
use super::party::Party;
use crate::control::dest::Dest;
use crate::control::parking::CODE;
use crate::control::routing::Outcome;
use crate::sip::g711;
use crate::sip::ivr;

/// How long a call stays parked before whoever parked it is rung.
#[cfg(test)]
const PATIENCE: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const PATIENCE: Duration = Duration::from_secs(120);
/// How long an intercom call waits for a phone that does not answer by itself.
const INTERCOM_RING: Duration = Duration::from_secs(20);

/// A parking place that is ours until dropped.
struct Place {
    server: Arc<SipServer>,
    number: u8,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.server.svc.routing.parking.free(self.number);
        self.server.lamp_changed(&format!("{CODE}{}", self.number));
    }
}

impl Call {
    /// Put the caller aside, with music, until somebody dials the place's code.
    ///
    /// Without a `by`, the caller is one of ours who dialled `*70` to be told a free place, and will
    /// then hand over the call they have on hold (an attended transfer): it takes their place here.
    pub(super) async fn park(&mut self, wanted: Option<u8>, mut by: Option<String>) -> Next {
        let lot = self.server.svc.routing.parking.clone();
        let Some(number) = lot.take(wanted, self.id) else {
            tracing::warn!(call_id = %self.id, "every parking place is taken");
            return match by {
                Some(by) if !by.is_empty() => Next::Go(Dest::Extension(by)),
                _ => self.unobtainable(486, "Busy Here", Outcome::Failed("PARKING_FULL")).await,
            };
        };
        let _place = Place { server: self.server.clone(), number };
        self.server.lamp_changed(&format!("{CODE}{number}"));
        loop {
            lot.describe(number, &self.caller.who.number, by.as_deref());
            let g = match self.answer().await {
                Ok(g) => g,
                Err(next) => return next,
            };
            let mut say = Vec::new();
            if by.is_none() {
                match self.prompt(&format!("digits/{number}"), g).await {
                    Some(p) => say.extend([p.clone(), g711::transcode_ulaw(&[0xff; 4000], g), p].concat()),
                    // As many beeps as the number.
                    None => (0..number).for_each(|_| {
                        say.extend(g711::beep(150, g));
                        say.extend(g711::transcode_ulaw(&[0xff; 1600], g));
                    }),
                }
            }
            tracing::info!(call_id = %self.id, place = number, ?by, caller = %self.caller.who.number, "parked");
            let music = if self.server.cfg.music_on_hold { self.server.svc.moh.for_codec(g) } else { Arc::default() };
            let (me, pt) = (self.caller.dialog.id, self.caller.codec.pt);
            let media = &mut self.caller.media;
            let waiting = async {
                ivr::play(media, pt, &say).await;
                let _ = tokio::time::timeout(PATIENCE, ivr::play_loop(media, pt, &music, &mut 0)).await;
            };
            match self.inbox.during(me, waiting).await {
                Err(Next::Swap(party)) => {
                    by = Some(self.caller.who.number.clone());
                    self.caller = *party;
                    self.caller.dialog.attach(&self.inbox.tx);
                }
                Err(next) => return next,
                Ok(()) => {
                    return match by {
                        Some(by) if !by.is_empty() => {
                            tracing::info!(call_id = %self.id, %by, "nobody took the parked call; ringing back");
                            Next::Go(Dest::Extension(by))
                        }
                        _ => Next::End(Outcome::Ended("NORMAL")),
                    };
                }
            }
        }
    }

    /// Take the call parked in a place, or be told a free one.
    pub(super) async fn unpark(&mut self, place: Option<u8>) -> Next {
        let Some(place) = place else { return Next::Go(Dest::Park { place: None, by: None }) };
        match self.server.svc.routing.parking.at(place) {
            Some(p) => self.take_over(p.call_id),
            None => self.unobtainable(404, "Not Found", Outcome::Failed("NOTHING_PARKED")).await,
        }
    }

    /// Answer a call ringing at `number`, or anywhere in a group or queue this extension is in.
    pub(super) async fn pick_up(&mut self, number: Option<&str>) -> Next {
        let me = self.caller.who.number.clone();
        let table = self.server.svc.table.get().await;
        let user = |n: &str| match table.extensions.get(n).map(|d| Dest::parse(d)) {
            Some(Dest::Extension(u)) => u,
            _ => n.to_string(),
        };
        let numbers = match number {
            Some(n) if self.server.may_dial(&me, n, &Dest::Echo).await => vec![user(n)],
            Some(_) => return self.unobtainable(403, "Forbidden", Outcome::Rejected("POLICY")).await,
            None => {
                let member = |m: &String| match Dest::parse(m) {
                    Dest::Extension(n) => Some(n),
                    _ => None,
                };
                let teams = table.teams.iter().map(|t| t.iter().filter_map(member).collect::<Vec<_>>());
                let mine = teams.filter(|t| t.iter().any(|n| *n == me || user(n) == me));
                mine.flatten().filter(|n| *n != me).map(|n| user(&n)).collect()
            }
        };
        match self.server.call_ringing_at(numbers.iter().map(String::as_str)) {
            Some(call) => self.take_over(call),
            None => self.unobtainable(404, "Not Found", Outcome::Failed("NOTHING_RINGING")).await,
        }
    }

    /// Leave this call to be who `call` is connected to.
    fn take_over(&self, call: Uuid) -> Next {
        tracing::info!(call_id = %self.id, takes = %call, by = %self.caller.who.number, "picking up a call");
        let server = self.server.clone();
        Next::Leave(Box::new(move |party| {
            let tx = server.calls.lock().expect("calls").get(&call).cloned();
            // If it is just now over, they are hung up on as they are dropped.
            if tx.is_none_or(|tx| tx.send(Event::PickUp(Box::new(party))).is_err()) {
                tracing::debug!(%call, "too late to pick up");
            }
        }))
    }

    /// Connect the caller to somebody who has picked up their call at another phone. `None` if they
    /// have no audio format in common, and nothing has changed.
    pub(super) async fn meet(&mut self, mut party: Party) -> Option<Next> {
        if !party.is_up() {
            let codec = match self.caller.is_up() {
                true => Some(self.caller.codec.clone()).filter(|c| party.offer.offers(c)).or_else(|| party.offer.select_g711()),
                false => party.offer.in_common(&self.caller.offer),
            };
            let Some(codec) = codec else {
                party.refuse(488, "Not Acceptable Here");
                return None;
            };
            party.dialog.attach(&self.inbox.tx);
            let te = party.te_pt;
            party.answer(codec, te).await;
        }
        Some(self.talk(party).await)
    }

    /// Speak to somebody through their phone's loudspeaker, without their having to pick up.
    pub(super) async fn call_intercom(&mut self, number: &str) -> Next {
        let me = self.caller.who.number.clone();
        self.dialled = number.into();
        if !self.server.may_dial(&me, number, &Dest::Echo).await {
            return self.unobtainable(403, "Forbidden", Outcome::Rejected("POLICY")).await;
        }
        let quiet = self.server.svc.table.get().await.quiet.contains(number);
        let phones = if quiet { Vec::new() } else { self.server.phones(number).await };
        if phones.is_empty() {
            return self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await;
        }
        // Not in the middle of another conversation.
        if phones.iter().any(|p| self.server.on_a_call(p.user())) {
            return self.unobtainable(486, "Busy Here", Outcome::Busy).await;
        }
        self.intercom = true;
        let rung = self.ring(phones.into_iter().map(Target::Phone).collect(), INTERCOM_RING).await;
        self.intercom = false;
        match rung {
            Err(next) => next,
            Ok(Rung::Answered(callee)) => self.talk(*callee).await,
            Ok(Rung::Declined(code)) => self.unobtainable(code, "Busy Here", Outcome::Busy).await,
            Ok(_) => self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await,
        }
    }
}
