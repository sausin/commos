//! Waiting in a queue: music and announcements until a member answers.

use super::*;
use super::call::{Call, Next};
use super::dial::Rung;
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use crate::sip::queuewait::{next_registered, WaitConfig};
use crate::sip::{g711, ivr};
use commos_core::entities::queue::QueueStrategy;

impl Call {
    pub(super) async fn queue(&mut self, id: Uuid) -> Next {
        let queue = match self.server.svc.store.get_queue(self.server.cfg.tenant, id).await {
            Ok(Some(q)) => q,
            other => {
                tracing::error!(call_id = %self.id, %id, error = ?other.err(), "queue not found");
                return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_QUEUE")).await;
            }
        };
        let wait = WaitConfig::from_max_wait_ms(queue.max_wait_ms);
        match self.wait_in_line(&queue.members, queue.strategy, wait).await {
            Err(next) => next,
            Ok(()) => match queue.overflow_ref.as_deref().filter(|r| !r.trim().is_empty()) {
                Some(to) => Next::Go(Dest::parse(to)),
                None => Next::End(Outcome::Ended("QUEUE_TIMEOUT")),
            },
        }
    }

    /// Keep the caller company until a member takes the call (`Err`), or they have waited long
    /// enough (`Ok`).
    pub(super) async fn wait_in_line(
        &mut self,
        members: &[String],
        strategy: QueueStrategy,
        wait: WaitConfig,
    ) -> Result<(), Next> {
        let g = self.answer().await?;
        let greeting = self.prompt("queue-greeting", g).await.unwrap_or_else(|| g711::beep(200, g));
        let still_here = self.prompt("queue-thankyou", g).await.unwrap_or_else(|| g711::beep(120, g));
        let music = if self.server.cfg.music_on_hold { self.server.svc.moh.for_codec(g) } else { Arc::default() };
        let pt = g.payload_type();
        self.play(&greeting).await?;

        let start = tokio::time::Instant::now();
        let mut announced = 0;
        let mut turn = self.server.rotation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut pos = 0;
        while !wait.overflow_due(start.elapsed()) {
            // Everybody who could take it now. Someone already on a call is left alone.
            let mut free = Vec::with_capacity(members.len());
            for m in members {
                let dest = Dest::parse(m);
                let busy = matches!(&dest, Dest::Extension(n) if self.server.on_a_call(n));
                free.push(if busy { Vec::new() } else { self.server.targets(&dest, &self.payer).await });
            }
            let targets: Vec<_> = if strategy == QueueStrategy::Ringall {
                free.into_iter().flatten().collect()
            } else {
                match next_registered(members, |m| members.iter().position(|x| x == m).is_some_and(|i| !free[i].is_empty()), turn) {
                    Some(i) => {
                        turn = i + 1;
                        std::mem::take(&mut free[i])
                    }
                    None => Vec::new(),
                }
            };
            if !targets.is_empty() {
                let mut ring = self.server.cfg.no_answer;
                if let Some(max) = wait.max_wait {
                    ring = ring.min(max.saturating_sub(start.elapsed()).max(Duration::from_secs(1)));
                }
                if let Rung::Answered(member) = self.ring_while(targets, ring, (pt, &music), &mut pos).await? {
                    return Err(self.talk(*member).await);
                }
            }
            if wait.announce_due(start.elapsed(), announced) {
                self.play(&still_here).await?;
                announced += 1;
            }
            let me = self.caller.dialog.id;
            let listening = ivr::play_loop(&mut self.caller.media, pt, &music, &mut pos);
            self.inbox.during(me, tokio::time::timeout(wait.poll_every, listening)).await?.ok();
        }
        tracing::info!(call_id = %self.id, waited_s = start.elapsed().as_secs(), "queue: waited long enough");
        Ok(())
    }
}
