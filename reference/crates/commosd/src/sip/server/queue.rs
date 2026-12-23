//! Waiting in a queue: music and announcements until a member answers, or a call back instead.
//!
//! Whoever came first is served first: a caller is put through only when there are more people free than
//! callers before them. Somebody who asked to be called back keeps their place,
//! unless they do not answer.

use super::*;
use super::call::{Call, Next};
use super::dial::{Rung, Target};
use super::party::Who;
use crate::control::dest::Dest;
use crate::control::routing::{OriginateRequest, Outcome};
use crate::sip::queuewait::{next_registered, WaitConfig};
use crate::sip::{g711::{self, G711}, ivr};
use commos_core::entities::call::{CallState, Direction};
use commos_core::entities::queue::{Queue, QueueStrategy};
use std::sync::atomic::{AtomicU64, Ordering};

/// How often to see whether it is somebody's turn to be called back.
const LOOK: Duration = Duration::from_secs(2);
/// How often to try to reach them, and how long to leave between.
const TRIES: u32 = 3;
const APART: Duration = Duration::from_secs(60);
/// After this long nobody expects the call any more.
const STALE: Duration = Duration::from_secs(4 * 3600);

/// A place in a queue, given up when dropped.
struct Place {
    server: Arc<SipServer>,
    queue: Uuid,
    key: u64,
}

impl Place {
    fn take(server: &Arc<SipServer>, queue: Uuid) -> Place {
        static KEYS: AtomicU64 = AtomicU64::new(1);
        let key = KEYS.fetch_add(1, Ordering::Relaxed);
        server.waiting_lines.lock().expect("queues").entry(queue).or_default().push(key);
        Place { server: server.clone(), queue, key }
    }

    /// How many came before.
    fn ahead(&self) -> usize {
        let lines = self.server.waiting_lines.lock().expect("queues");
        lines.get(&self.queue).and_then(|l| l.iter().position(|k| *k == self.key)).unwrap_or(0)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut lines = self.server.waiting_lines.lock().expect("queues");
        if let Some(line) = lines.get_mut(&self.queue) {
            line.retain(|k| *k != self.key);
            if line.is_empty() {
                lines.remove(&self.queue);
            }
        }
    }
}

impl Call {
    pub(super) async fn queue(&mut self, id: Uuid) -> Next {
        let queue = match self.server.svc.store.get_queue(self.server.cfg.tenant, id).await {
            Ok(Some(q)) => q,
            other => {
                tracing::error!(call_id = %self.id, %id, error = ?other.err(), "queue not found");
                return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_QUEUE")).await;
            }
        };
        match self.wait_in_line(&queue).await {
            Err(next) => next,
            Ok(()) => match queue.overflow_ref.as_deref().filter(|r| !r.trim().is_empty()) {
                Some(to) => Next::Go(Dest::parse(to)),
                None => Next::End(Outcome::Ended("QUEUE_TIMEOUT")),
            },
        }
    }

    /// Keep the caller company until a member takes the call (`Err`), or they have waited long
    /// enough (`Ok`).
    async fn wait_in_line(&mut self, queue: &Queue) -> Result<(), Next> {
        let wait = WaitConfig::from_max_wait_ms(queue.max_wait_ms);
        let g = self.answer().await?;
        let place = Place::take(&self.server, queue.base.id);
        let greeting = self.prompt("queue-greeting", g).await.unwrap_or_else(|| g711::beep(200, g));
        let still_here = self.prompt("queue-thankyou", g).await.unwrap_or_else(|| g711::beep(120, g));
        let offer = self.callback_offer(queue, g).await;
        let music = if self.server.cfg.music_on_hold { self.server.svc.moh.for_codec(g) } else { Arc::default() };
        let pt = g.payload_type();
        self.play(&greeting).await?;

        let start = tokio::time::Instant::now();
        let mut announced = 0;
        let mut told = false;
        let mut turn = self.server.rotation.fetch_add(1, Ordering::Relaxed);
        let mut pos = 0;
        while !wait.overflow_due(start.elapsed()) {
            let mut free = self.server.free_members(queue, &self.payer).await;
            let ahead = place.ahead();
            let targets: Vec<_> = if free.iter().filter(|f| !f.is_empty()).count() <= ahead {
                Vec::new() // for those before them
            } else if queue.strategy == QueueStrategy::Ringall {
                free.into_iter().flatten().collect()
            } else {
                match next_free(&queue.members, &free, turn) {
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
                    drop(place);
                    return Err(self.talk(*member).await);
                }
            }
            let due = wait.announce_due(start.elapsed(), announced);
            if due {
                self.play(&still_here).await?;
                announced += 1;
            }
            // At once if they have to wait, and then now and again.
            if due || !std::mem::replace(&mut told, true) {
                if queue.tell_position.unwrap_or(true) {
                    let said = self.position(place.ahead(), g).await;
                    self.play(&said).await?;
                }
                if let Some(offer) = &offer {
                    if self.ask(offer, Duration::from_secs(3)).await? == Some('1') {
                        let bye = self.prompt("vm-goodbye", g).await.unwrap_or_else(|| g711::beep(400, g));
                        tracing::info!(call_id = %self.id, "queue: wants to be called back");
                        tokio::spawn(call_back(place, queue.clone(), self.caller.who.clone()));
                        self.play(&bye).await?;
                        return Err(Next::End(Outcome::Ended("CALL_BACK")));
                    }
                }
            }
            let me = self.caller.dialog.id;
            let listening = ivr::play_loop(&mut self.caller.media, pt, &music, &mut pos);
            self.inbox.during(me, tokio::time::timeout(wait.poll_every, listening)).await?.ok();
        }
        tracing::info!(call_id = %self.id, waited_s = start.elapsed().as_secs(), "queue: waited long enough");
        Ok(())
    }

    /// What offers to call them back, if the queue does that and we could.
    async fn callback_offer(&self, queue: &Queue, g: G711) -> Option<Vec<u8>> {
        let recording = queue.callback_object_id?;
        let who = &self.caller.who;
        if !self.server.can_call_back(queue, who).await {
            tracing::info!(call_id = %self.id, number = %who.number, "queue: no call back offered to this number");
            return None;
        }
        match self.server.svc.objects.get_bytes(self.server.cfg.tenant, recording).await {
            Ok((_, bytes)) => Some(g711::transcode_ulaw(&bytes, g)), // kept as μ-law
            Err(e) => {
                tracing::warn!(error = %e, %recording, "queue: the recording that offers to call back is missing");
                None
            }
        }
    }

    /// "You are next", or "you are caller number three". Nothing if the recordings are not installed.
    async fn position(&self, ahead: usize, g: G711) -> Vec<u8> {
        let mut names = match ahead {
            0 => vec!["queue-youarenext".to_string()],
            _ => vec!["queue-thereare".to_string()],
        };
        if ahead > 0 {
            names.extend(spoken(ahead + 1));
            names.push("queue-callswaiting".into());
        }
        let mut said = Vec::new();
        for n in &names {
            match self.prompt(n, g).await {
                Some(p) => said.extend(p),
                None => return Vec::new(), // half a sentence is worse than none
            }
        }
        said
    }
}

/// The recordings that say a number. Beyond 99 it is only "ninety-nine", which is bad enough.
fn spoken(n: usize) -> Vec<String> {
    let digits = |n: usize| format!("digits/{n}");
    match n.min(99) {
        n @ 0..=20 => vec![digits(n)],
        n if n % 10 == 0 => vec![digits(n)],
        n => vec![digits(n - n % 10), digits(n % 10)],
    }
}

fn next_free(members: &[String], free: &[Vec<Target>], from: usize) -> Option<usize> {
    next_registered(members, |m| members.iter().position(|x| x == m).is_some_and(|i| !free[i].is_empty()), from)
}

impl SipServer {
    /// What to ring for each member who could take a call now. Someone already on a call is left alone.
    async fn free_members(&self, queue: &Queue, payer: &str) -> Vec<Vec<Target>> {
        let mut free = Vec::with_capacity(queue.members.len());
        for m in &queue.members {
            let dest = Dest::parse(m);
            let busy = matches!(&dest, Dest::Extension(n) if self.on_a_call(n));
            free.push(if busy { Vec::new() } else { self.targets(&dest, payer).await });
        }
        free
    }

    /// Whether the queue's members may call this number. A caller can claim to be anybody, and must not have
    /// us call an expensive number that way.
    async fn can_call_back(&self, queue: &Queue, who: &Who) -> bool {
        if who.internal {
            return true;
        }
        let member = queue.members.iter().find_map(|m| match Dest::parse(m) {
            Dest::Extension(n) => Some(n),
            _ => None,
        });
        match member {
            Some(m) => !self.is_emergency(&who.number) && self.way_out(&who.number, &m, false).await.is_ok(),
            None => false,
        }
    }
}

/// When it is their turn, ring a member, and connect whoever answers to them.
async fn call_back(mut place: Place, queue: Queue, who: Who) {
    let (server, tenant) = (place.server.clone(), place.server.cfg.tenant);
    let (direction, to_ref) = match who.internal {
        true => (Direction::Internal, format!("sip:{}", who.number)),
        false => (Direction::Outbound, format!("external:{}", who.number)),
    };
    let start = tokio::time::Instant::now();
    let mut turn = server.rotation.fetch_add(1, Ordering::Relaxed);
    let mut tries = 0;
    while tries < TRIES && start.elapsed() < STALE {
        tokio::time::sleep(LOOK).await;
        if place.ahead() > 0 {
            continue;
        }
        let free = server.free_members(&queue, "").await;
        let Some(i) = next_free(&queue.members, &free, turn) else { continue };
        turn = i + 1;
        tries += 1;
        tracing::info!(queue = %queue.base.id, number = %who.number, tries, "queue: calling back");
        let req = OriginateRequest {
            direction,
            from_ref: queue.members[i].clone(),
            to_ref: to_ref.clone(),
            idempotency_key: None,
        };
        let id = match server.svc.routing.originate(tenant, req).await {
            Ok(call) => call.base.id,
            Err(e) => {
                tracing::warn!(error = %e, "queue: cannot call back");
                return;
            }
        };
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match server.svc.store.get_call(tenant, id).await {
                Ok(Some(c)) if matches!(c.state, CallState::Answered | CallState::Held | CallState::Ended) => return,
                Ok(Some(c)) if !c.state.is_terminal() => {}
                _ => break,
            }
        }
        if tries < TRIES {
            // Nobody waits for somebody who did not answer: next time it is behind those who came since.
            drop(place);
            tokio::time::sleep(APART).await;
            place = Place::take(&server, queue.base.id);
        }
    }
    tracing::warn!(queue = %queue.base.id, number = %who.number, "queue: gave up calling back");
}

#[cfg(test)]
mod tests {
    #[test]
    fn says_numbers() {
        let said = |n| super::spoken(n).join(" ").replace("digits/", "");
        assert_eq!([said(2), said(13), said(40), said(57), said(400)], ["2", "13", "40", "50 7", "90 9"]);
    }
}
