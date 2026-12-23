//! Calls placed and changed through the API.

use super::*;
use super::call::{self, Call, Event};
use super::dial::{Placing, Rung, Target};
use super::party::{common_offer, Who};
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use crate::media::{MediaCommand, MediaFact};

impl SipServer {
    /// Carry out a command of the control plane's on the actual phones.
    pub(super) async fn carry_out(self: Arc<Self>, cmd: MediaCommand) {
        {
            match cmd {
                MediaCommand::Originate { tenant_id, call_id, from_ref, to_ref } => {
                    tokio::spawn(Box::pin(self.clone().click_to_call(tenant_id, call_id, from_ref, to_ref)));
                }
                MediaCommand::Hold { call_id } => self.tell(call_id, Event::SetHold(true)),
                MediaCommand::Resume { call_id } => self.tell(call_id, Event::SetHold(false)),
                MediaCommand::Hangup { call_id } => self.tell(call_id, Event::Hangup),
                MediaCommand::Transfer { call_id, to_ref, by } => {
                    let by = by.map(|b| match Dest::parse(&b) {
                        Dest::Extension(n) | Dest::External(n) => n,
                        _ => b,
                    });
                    let to = self.dest_of(&to_ref, by.as_deref().unwrap_or_default()).await;
                    self.tell(call_id, Event::Transfer { to, by });
                }
                MediaCommand::Add { call_id, to_ref } => {
                    let to = self.dest_of(&to_ref, "").await;
                    self.tell(call_id, Event::Add(to));
                }
            }
        }
    }

    pub(super) fn tell(&self, call_id: Uuid, event: Event) {
        if let Some(tx) = self.calls.lock().expect("calls").get(&call_id) {
            let _ = tx.send(event);
        }
    }

    /// What a `destination_ref` from the API means: a plain number is taken as if dialled.
    pub(super) async fn dest_of(&self, r: &str, caller: &str) -> Dest {
        match Dest::parse(r) {
            Dest::Extension(n) => self.dialled(&n, caller).await,
            other => other,
        }
    }

    /// Ring `from`'s phone; when it is picked up, call `to` from it.
    async fn click_to_call(self: Arc<Self>, tenant: Uuid, id: Uuid, from: String, to: String) {
        let fail = |outcome| {
            let routing = self.svc.routing.clone();
            async move {
                if let Err(e) = routing.finish(tenant, id, outcome).await {
                    tracing::warn!(error = %e, call_id = %id, "cannot record the end of a call");
                }
            }
        };
        if tenant != self.cfg.tenant {
            tracing::warn!(call_id = %id, %tenant, "call placed for a tenant with no phones here");
            return fail(Outcome::Failed("NO_PHONES_FOR_TENANT")).await;
        }
        let from_dest = self.dest_of(&from, "").await;
        let caller = match &from_dest {
            Dest::Extension(n) | Dest::External(n) => n.clone(),
            _ => String::new(),
        };
        let dest = self.dest_of(&to, &caller).await;
        // Somebody placing a call is not disturbed by it.
        let targets = match &from_dest {
            Dest::Extension(n) => self.phones(n).await.into_iter().map(Target::Phone).collect(),
            other => self.targets(other, "").await,
        };
        if targets.is_empty() {
            tracing::warn!(call_id = %id, %from, "cannot place call: that phone is not registered");
            return fail(Outcome::Failed("CALLER_OFFLINE")).await;
        }
        let dialled = match &dest {
            Dest::Extension(n) | Dest::External(n) => n.clone(),
            _ => to.clone(),
        };
        let (mut inbox, keys) = call::open(&self, id);
        let ringing = MediaFact::Rang { tenant_id: tenant, call_id: id };
        if let Err(e) = self.svc.routing.apply_fact(ringing).await {
            tracing::debug!(error = %e, call_id = %id, "recording that the call is ringing");
        }
        // Their phone shows who they are about to be connected to.
        let placing = Placing {
            call_id: id,
            from: Who { number: dialled.clone(), name: None, internal: matches!(dest, Dest::Extension(_)) },
            via_did: None,
            offer: common_offer(),
            early: None,
            intercom: false,
        };
        // No party of the call can hang up yet: there is only the API to call it off.
        let rung = inbox.during(0, self.ring_all(targets, &placing, self.cfg.no_answer)).await;
        let outcome = match rung {
            Ok(Rung::Answered(party)) => {
                let mut call = Call::new(self.clone(), id, *party, inbox, keys, dialled, None);
                call.invited = true;
                return call.run(dest).await;
            }
            Ok(Rung::Declined(_)) => Outcome::Rejected("CALLER_DECLINED"),
            Ok(Rung::NoAnswer) => Outcome::NoAnswer,
            Ok(Rung::Failed(_)) => Outcome::Failed("CALLER_UNREACHABLE"),
            Err(_) => Outcome::Ended("API"),
        };
        self.calls.lock().expect("calls").remove(&id);
        fail(outcome).await;
    }
}
