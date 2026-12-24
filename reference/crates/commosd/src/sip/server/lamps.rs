//! Busy lamps: telling phones what an extension or a parking place is doing (RFC 4235), and how many
//! messages are waiting (RFC 3842), when they subscribe (RFC 6665).
//!
//! Each subscription has a small task that sends the phone the state whenever it has changed since
//! the last time, one at a time, so changes that come close together become one message and never
//! arrive out of order.

use super::*;
use crate::control::rules::Say;
use crate::control::dest::Dest;
use crate::control::parking;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::time::Instant;

/// The longest a subscription lasts without being renewed.
const LONGEST: u64 = 3600;
/// More than any office's phones have keys; a limit on what a misbehaving one can use up.
const MOST: usize = 10_000;

#[derive(Default)]
pub(super) struct Lamps {
    watches: Mutex<HashMap<String, Arc<Watch>>>,
    /// The calls ringing at each extension, oldest first.
    ringing: Mutex<HashMap<String, Vec<Uuid>>>,
    /// Who is connected to whom, by call.
    talking: Mutex<HashMap<Uuid, Vec<String>>>,
}

/// What the phones are doing at this moment, for somebody looking at all of them.
#[derive(Default, serde::Serialize)]
pub struct Lit {
    /// Only those that are doing something.
    pub items: Vec<LitExtension>,
    pub talking: Vec<Talking>,
}

#[derive(serde::Serialize)]
pub struct LitExtension {
    pub number: String,
    pub state: &'static str,
    /// The calls ringing there.
    pub calls: Vec<Uuid>,
}

/// The parties to a call as it is now, which after a transfer or in a group are not who its record began with.
#[derive(serde::Serialize)]
pub struct Talking {
    pub call_id: Uuid,
    pub caller: String,
    pub callee: String,
    /// Whoever was added to the call.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<String>,
}

struct Watch {
    dialog: Dialog,
    /// What it is about, and the name its phones register under if that is another.
    number: String,
    user: String,
    about: About,
    /// The phone asking is a Snom, which picks calls up in its own way.
    snom: bool,
    until: Mutex<Instant>,
    wake: Notify,
    /// The phone is owed an answer even if nothing has changed.
    due: AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum About {
    Calls,
    Messages,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Lamp {
    Idle,
    Ringing,
    Busy,
}

/// An extension being rung, for as long as this exists.
pub(super) struct RingingAt {
    server: Arc<SipServer>,
    number: String,
    call: Uuid,
}

impl Drop for RingingAt {
    fn drop(&mut self) {
        let mut ringing = self.server.lamps.ringing.lock().expect("ringing");
        if let Some(calls) = ringing.get_mut(&self.number) {
            if let Some(i) = calls.iter().position(|c| *c == self.call) {
                calls.remove(i);
            }
            if calls.is_empty() {
                ringing.remove(&self.number);
            }
        }
        drop(ringing);
        self.server.lamp_changed(&self.number);
    }
}

impl SipServer {
    pub(super) fn ringing_at(self: &Arc<Self>, number: &str, call: Uuid) -> RingingAt {
        self.lamps.ringing.lock().expect("ringing").entry(number.into()).or_default().push(call);
        self.lamp_changed(number);
        RingingAt { server: self.clone(), number: number.into(), call }
    }

    /// The call that has been ringing longest at any of `numbers`.
    pub(super) fn call_ringing_at<'a>(&self, numbers: impl IntoIterator<Item = &'a str>) -> Option<Uuid> {
        let ringing = self.lamps.ringing.lock().expect("ringing");
        // Ids sort by when they were made.
        numbers.into_iter().filter_map(|n| ringing.get(n)?.first().copied()).min_by_key(|id| id.to_string())
    }

    /// What an extension (by the name its phones register under) or parking place is doing.
    pub(super) fn lamp(&self, number: &str) -> Lamp {
        if let Some(Some(place)) = parking::place(number) {
            return if self.svc.routing.parking.at(place).is_some() { Lamp::Busy } else { Lamp::Idle };
        }
        if self.lamps.ringing.lock().expect("ringing").contains_key(number) {
            Lamp::Ringing
        } else if self.on_a_call(number) {
            Lamp::Busy
        } else {
            Lamp::Idle
        }
    }

    /// Every extension that is ringing or on a call.
    pub fn lit(&self) -> Lit {
        let ringing = self.lamps.ringing.lock().expect("ringing").clone();
        let busy: Vec<String> =
            self.lines.lock().expect("lines").keys().filter(|n| !ringing.contains_key(*n)).cloned().collect();
        let mut items: Vec<_> = ringing
            .into_iter()
            .map(|(number, calls)| LitExtension { number, state: "RINGING", calls })
            .chain(busy.into_iter().map(|number| LitExtension { number, state: "BUSY", calls: Vec::new() }))
            .collect();
        items.sort_by(|a, b| a.number.cmp(&b.number));
        let talking = self.lamps.talking.lock().expect("talking");
        let show = |(id, who): (&Uuid, &Vec<String>)| match &who[..] {
            [a, b, others @ ..] => {
                Some(Talking { call_id: *id, caller: a.clone(), callee: b.clone(), others: others.to_vec() })
            }
            _ => None,
        };
        Lit { items, talking: talking.iter().filter_map(show).collect() }
    }

    /// Note who is connected to whom on a call, or that nobody is any more.
    pub(super) fn note_talking(&self, call: Uuid, parties: &[&str]) {
        let mut talking = self.lamps.talking.lock().expect("talking");
        match parties {
            [] => talking.remove(&call),
            who => talking.insert(call, who.iter().map(|n| n.to_string()).collect()),
        };
    }

    /// `number` may be doing something else than it was.
    pub(super) fn lamp_changed(&self, number: &str) {
        self.wake_watches(About::Calls, number);
    }

    fn wake_watches(&self, about: About, number: &str) {
        for w in self.lamps.watches.lock().expect("watches").values() {
            if w.about == about && (w.user == number || w.number == number) {
                w.wake.notify_one();
            }
        }
    }

    /// Keep every phone's message lamp right, however messages come and go.
    pub(super) async fn follow_mailboxes(self: Arc<Self>) {
        let mut changes = self.svc.voicemails.watch();
        loop {
            match changes.recv().await {
                Ok(mailbox) => {
                    self.show_waiting(&mailbox, false).await;
                    self.wake_watches(About::Messages, &mailbox);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return,
            }
        }
    }

    pub(super) async fn on_subscribe(self: &Arc<Self>, resp: &Responder, msg: &SipMessage) -> std::io::Result<()> {
        let event = msg.header("Event").unwrap_or_default().split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        let about = match event.as_str() {
            "dialog" => About::Calls,
            "message-summary" => About::Messages,
            _ => {
                let offered = [("Allow-Events", "dialog, message-summary".to_string())];
                return resp.send(message::response_with(msg, 489, "Bad Event", &offered).as_bytes()).await;
            }
        };
        let expires = msg.header("Expires").and_then(|e| e.trim().parse().ok()).unwrap_or(LONGEST).min(LONGEST);
        let until = Instant::now() + Duration::from_secs(expires);
        let known = self.lamps.watches.lock().expect("watches").get(msg.call_id().unwrap_or_default()).cloned();
        if let Some(w) = known {
            // Renewed, or the first request again because our answer was lost.
            let first = msg.to_tag().is_none() && msg.from_tag().unwrap_or_default() == w.dialog.tags().1;
            if w.dialog.sent(msg) || first {
                *w.until.lock().expect("until") = until;
                w.dialog.set_flow(resp.clone());
                resp.send(self.accepted(msg, &w, expires, resp).as_bytes()).await?;
                w.due.store(true, Ordering::Relaxed);
                w.wake.notify_one();
                return Ok(());
            }
        }
        if msg.to_tag().is_some() {
            return self.reply(resp, msg, 481, "Call/Transaction Does Not Exist").await;
        }
        let from = msg.header("From").and_then(extract_uri).and_then(|u| user_part(&u).map(str::to_string)).unwrap_or_default();
        if self.auth_required_from(resp) {
            let Some(user) = self.digest_ok(msg, "SUBSCRIBE", resp.peer().ip()).await else {
                return self.send_challenge(resp, msg).await;
            };
            if !from.eq_ignore_ascii_case(&user) {
                return self.reply(resp, msg, 403, "Forbidden").await;
            }
        }
        let number = msg.request_uri().and_then(user_part).map(transfer::percent_decode).unwrap_or_else(|| from.clone());
        let allowed = match about {
            About::Messages => number == from,
            // Whoever may not call somebody has no business knowing when they are on the phone.
            About::Calls => parking::place(&number).is_some() || self.rule_for(&from, &number).await != Some(Say::No),
        };
        if !self.is_ours(&from).await || !allowed {
            return self.reply(resp, msg, 403, "Forbidden").await;
        }
        let user = match self.svc.table.get().await.extensions.get(&number).map(|d| Dest::parse(d)) {
            Some(Dest::Extension(u)) => u,
            _ => number.clone(),
        };
        let own = format!("<sip:{number}@{}>", self.cfg.media_ip);
        let watch = Arc::new(Watch {
            dialog: Dialog::from_invite(msg, resp, &message::rand_tag(), &own),
            number,
            user,
            about,
            snom: msg.header("User-Agent").is_some_and(|ua| ua.to_ascii_lowercase().contains("snom")),
            until: Mutex::new(until),
            wake: Notify::new(),
            due: AtomicBool::new(true),
        });
        let room = {
            let mut watches = self.lamps.watches.lock().expect("watches");
            if watches.contains_key(&watch.dialog.call_id) {
                return Ok(()); // the same request, being handled already
            }
            let room = watches.len() < MOST;
            if room {
                watches.insert(watch.dialog.call_id.clone(), watch.clone());
            }
            room
        };
        if !room {
            return self.reply(resp, msg, 503, "Service Unavailable").await;
        }
        let sent = resp.send(self.accepted(msg, &watch, expires, resp).as_bytes()).await;
        tracing::debug!(%from, number = %watch.number, %event, expires, "lamp watched");
        tokio::spawn(self.clone().keep_informed(watch));
        sent
    }

    fn accepted(&self, msg: &SipMessage, w: &Watch, expires: u64, resp: &Responder) -> String {
        let r = self.response(msg, &w.dialog, 200, "OK", None, resp);
        r.replacen("\r\nContact:", &format!("\r\nExpires: {expires}\r\nContact:"), 1)
    }

    /// Tell a phone what it wants to know until it no longer does.
    async fn keep_informed(self: Arc<Self>, w: Arc<Watch>) {
        let (event, kind) = match w.about {
            About::Calls => ("dialog", "application/dialog-info+xml"),
            About::Messages => ("message-summary", "application/simple-message-summary"),
        };
        let mut told = None;
        let mut version = 0;
        loop {
            let until = *w.until.lock().expect("until");
            let over = until <= Instant::now();
            let now = match w.about {
                About::Calls => (self.lamp(&w.user), (0, 0)),
                About::Messages => {
                    let count = self.svc.voicemails.mailbox_summary(self.cfg.tenant, &w.number).await;
                    (Lamp::Idle, count.unwrap_or_default())
                }
            };
            if w.due.swap(false, Ordering::Relaxed) || over || told != Some(now) {
                let body = match w.about {
                    About::Calls => dialog_info(&w.number, self.cfg.media_ip, version, now.0, w.snom),
                    About::Messages => voicemail::summary(&format!("sip:{}@{}", w.number, self.cfg.media_ip), now.1),
                };
                version += 1;
                told = Some(now);
                let state = match over {
                    true => "terminated;reason=timeout".to_string(),
                    false => format!("active;expires={}", until.duration_since(Instant::now()).as_secs()),
                };
                let headers = [
                    ("Event", event.to_string()),
                    ("Subscription-State", state),
                    ("Contact", self.contact("commos", &w.dialog.flow())),
                ];
                let answer = self.request_in(&w.dialog, "NOTIFY", &headers, Some((kind, &body))).await;
                // Gone, or restarted and subscribed afresh.
                if !over && answer.and_then(|a| a.status()).is_none_or(|s| s >= 300) {
                    break;
                }
            }
            if over {
                break;
            }
            tokio::select! {
                _ = w.wake.notified() => {}
                _ = tokio::time::sleep_until(until) => {}
            }
        }
        self.lamps.watches.lock().expect("watches").remove(&w.dialog.call_id);
    }
}

/// Snom phones pick up a ringing call by calling the address that is said to be at the other end, so that is
/// the code for picking up. Others would show it.
fn dialog_info(number: &str, ip: IpAddr, version: u32, lamp: Lamp, snom: bool) -> String {
    let (direction, state) = match lamp {
        Lamp::Idle => ("", "terminated"),
        Lamp::Ringing => (" direction=\"recipient\"", "early"),
        Lamp::Busy => ("", "confirmed"),
    };
    // It is part of an address a phone sent us.
    let number: String = number.chars().filter(|c| c.is_ascii_alphanumeric() || "*#+-_.".contains(*c)).collect();
    let ends = match lamp {
        Lamp::Ringing if snom => format!(
            "<local><identity>sip:{number}@{ip}</identity><target uri=\"sip:{number}@{ip}\"/></local>\
             <remote><identity>sip:{number}@{ip}</identity><target uri=\"sip:**{number}@{ip}\"/></remote>"
        ),
        _ => String::new(),
    };
    format!(
        "<?xml version=\"1.0\"?>\r\n\
         <dialog-info xmlns=\"urn:ietf:params:xml:ns:dialog-info\" version=\"{version}\" state=\"full\" entity=\"sip:{number}@{ip}\">\r\n\
         <dialog id=\"{number}\"{direction}>{ends}<state>{state}</state></dialog>\r\n\
         </dialog-info>\r\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snom_is_told_how_to_pick_up() {
        let ip = "10.0.0.6".parse().unwrap();
        let ringing = |snom| dialog_info("201", ip, 3, Lamp::Ringing, snom);
        assert!(ringing(true).contains("<target uri=\"sip:**201@10.0.0.6\"/></remote><state>early</state>"));
        assert!(!ringing(false).contains("remote"));
        assert!(!dialog_info("201", ip, 3, Lamp::Busy, true).contains("remote"));
    }
}
