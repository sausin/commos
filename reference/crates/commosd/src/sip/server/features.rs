//! Codes dialled on a phone to change how its extension behaves, and call flows.

use super::*;
use super::call::{Call, Next};
use crate::control::dest::Dest;
use crate::control::flow::Node;
use crate::control::parking;
use crate::control::provisioning::ExtensionPatch;
use crate::control::routing::Outcome;
use crate::control::rules::{self, Say, Subject};
use crate::sip::g711::{self, G711};
use commos_core::entities::forwarding::ForwardMode;

/// What a code does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Code {
    Forward(ForwardMode),
    StopForwarding(ForwardMode),
    DoNotDisturb(bool),
    CallBack,
    /// Answer a call ringing at another phone: one of a group's, or a particular one's.
    PickUpGroup,
    PickUp,
    Park,
    Intercom,
    /// Speak through all of a group's phones.
    Page,
}

/// The codes, as people know them from other phone systems.
const CODES: &[(&str, Code)] = &[
    ("*72", Code::Forward(ForwardMode::Always)),
    ("*73", Code::StopForwarding(ForwardMode::Always)),
    ("*90", Code::Forward(ForwardMode::Busy)),
    ("*91", Code::StopForwarding(ForwardMode::Busy)),
    ("*92", Code::Forward(ForwardMode::NoAnswer)),
    ("*93", Code::StopForwarding(ForwardMode::NoAnswer)),
    ("*78", Code::DoNotDisturb(true)),
    ("*79", Code::DoNotDisturb(false)),
    ("*69", Code::CallBack),
    ("*70", Code::Park),
    ("*80", Code::Intercom),
    ("*81", Code::Page),
    ("*8", Code::PickUpGroup),
    ("**", Code::PickUp),
];

/// The code in what was dialled, and what follows it.
fn read_code(dialled: &str) -> Option<(Code, &str)> {
    CODES.iter().find_map(|(c, code)| {
        let rest = dialled.strip_prefix(c)?;
        let fits = match code {
            Code::Forward(_) => true,
            Code::PickUp | Code::Intercom | Code::Page => !rest.is_empty(),
            Code::Park => parking::place(dialled).is_some(),
            _ => rest.is_empty(),
        };
        fits.then_some((*code, rest))
    })
}

pub(super) fn is_code(dialled: &str) -> bool {
    read_code(dialled).is_some()
}

impl SipServer {
    /// Whether the calling rules let an extension dial `number`, if they say anything about it.
    pub(super) async fn rule_for(&self, extension: &str, number: &str) -> Option<Say> {
        let table = self.svc.table.get().await;
        rules::verdict(&table.policies, Subject::Extension(extension), number, &self.cfg.default_cc)
    }

    /// Whether an extension may dial `number`, which means `dest`. Calls that go outside are judged
    /// when they do.
    pub(super) async fn may_dial(&self, extension: &str, number: &str, dest: &Dest) -> bool {
        matches!(dest, Dest::External(_))
            || number.starts_with('*')
            || !matches!(self.rule_for(extension, number).await, Some(Say::No | Say::AskWho))
    }

    /// Whether somebody outside is blocked from calling `number`.
    pub(super) async fn is_blocked(&self, caller: &str, number: &str) -> bool {
        let table = self.svc.table.get().await;
        rules::verdict(&table.policies, Subject::Caller(caller), number, &self.cfg.default_cc) == Some(Say::No)
    }
}

impl Call {
    /// Carry out a feature code.
    pub(super) async fn feature(&mut self, dialled: String) -> Next {
        let me = self.caller.who.number.clone();
        let Some((code, rest)) = read_code(&dialled).filter(|_| self.caller.who.internal) else {
            return self.unobtainable(404, "Not Found", Outcome::Failed("UNALLOCATED_NUMBER")).await;
        };
        match code {
            Code::PickUpGroup => return self.pick_up(None).await,
            Code::PickUp => return self.pick_up(Some(rest)).await,
            Code::Intercom => return self.call_intercom(rest).await,
            Code::Page => return self.page(rest).await,
            Code::Park => return self.unpark(parking::place(&dialled).flatten()).await,
            _ => {}
        }
        if code == Code::CallBack {
            return match self.last_caller(&me).await {
                Some(n) => Next::Go(self.server.dialled(&n, &me).await),
                None => self.unobtainable(404, "Not Found", Outcome::Failed("NOBODY_CALLED")).await,
            };
        }
        let done = async {
            let g = self.answer().await?;
            let said: Option<&[&str]> = match code {
                Code::Forward(mode) => {
                    let to = match rest {
                        "" => {
                            let which = self.prompt("ent-target-attendant", g).await;
                            self.ask_number(&which.unwrap_or_else(|| g711::beep(200, g))).await?.unwrap_or_default()
                        }
                        n => n.to_string(),
                    };
                    match self.forward_target(&me, &to).await {
                        Some(to) => self.set_forwarding(&me, mode, Some(to)).await.then_some(&["call-forwarding", "activated"]),
                        None => None,
                    }
                }
                Code::StopForwarding(mode) => {
                    self.set_forwarding(&me, mode, None).await.then_some(&["call-forwarding", "de-activated"])
                }
                Code::DoNotDisturb(on) => {
                    let said = if on { &["do-not-disturb", "activated"] } else { &["do-not-disturb", "de-activated"] };
                    self.set_do_not_disturb(&me, on).await.then_some(said)
                }
                _ => None,
            };
            match said {
                Some(words) => {
                    let mut audio = confirmation(g);
                    for w in words {
                        audio.extend(self.prompt(w, g).await.unwrap_or_default());
                    }
                    self.play(&audio).await?;
                    Ok(Next::End(Outcome::Ended("NORMAL")))
                }
                None => Ok(self.unobtainable(403, "Forbidden", Outcome::Rejected("FEATURE_REFUSED")).await),
            }
        };
        done.await.unwrap_or_else(|next| next)
    }

    /// Where `to` would forward, if `me` may call it.
    async fn forward_target(&self, me: &str, to: &str) -> Option<String> {
        if to.is_empty() || to == me {
            return None;
        }
        match self.server.dialled(to, me).await {
            Dest::External(n) => {
                let (_, n) = self.server.way_out(&n, me, false).await.ok()?;
                Some(format!("external:{n}"))
            }
            Dest::Extension(n) if self.server.is_ours(&n).await && self.server.may_dial(me, &n, &Dest::Echo).await => {
                Some(format!("sip:{n}"))
            }
            _ => None,
        }
    }

    async fn set_forwarding(&self, me: &str, mode: ForwardMode, to: Option<String>) -> bool {
        let r = self.server.svc.ringing.set_forwarding(self.server.cfg.tenant, me, mode, to.clone()).await;
        self.server.svc.table.invalidate();
        match r {
            Ok(()) => tracing::info!(extension = me, ?mode, ?to, "forwarding changed from the phone"),
            Err(ref e) => tracing::warn!(error = %e, extension = me, "cannot change forwarding"),
        }
        r.is_ok()
    }

    async fn set_do_not_disturb(&self, me: &str, on: bool) -> bool {
        let table = self.server.svc.table.get().await;
        let Some(id) = table.ids.get(me) else {
            tracing::warn!(extension = me, "cannot set do-not-disturb: this phone has no extension of its own");
            return false;
        };
        let patch = ExtensionPatch { do_not_disturb: Some(on), ..Default::default() };
        let r = self.server.svc.provisioning.update_extension(self.server.cfg.tenant, *id, patch).await;
        self.server.svc.table.invalidate();
        if let Err(e) = &r {
            tracing::warn!(error = %e, extension = me, "cannot set do-not-disturb");
        }
        r.is_ok()
    }

    /// Who called this extension last.
    async fn last_caller(&self, me: &str) -> Option<String> {
        let table = self.server.svc.table.get().await;
        let recent = self.server.svc.store.list_calls(self.server.cfg.tenant, 200, Some("newest".into())).await.ok()?;
        let mine = Dest::Extension(me.into());
        recent.items.iter().find_map(|c| {
            let to = Dest::parse(&c.to_ref);
            let reached = match &to {
                Dest::Extension(n) => table.dids.get(n).map_or(to == mine, |d| Dest::parse(d) == mine),
                _ => false,
            };
            match Dest::parse(&c.from_ref) {
                Dest::Extension(n) if reached && n != me => Some(n),
                _ => None,
            }
        })
    }

    /// Follow a call flow until it sends the call somewhere.
    pub(super) async fn flow(&mut self, id: Uuid) -> Next {
        let table = self.server.svc.table.get().await;
        let Some(flow) = table.flows.get(&id) else {
            tracing::error!(call_id = %self.id, %id, "call flow not found, or never published");
            return self.unobtainable(404, "Not Found", Outcome::Failed("NO_SUCH_FLOW")).await;
        };
        let mut at = &flow.entry;
        // As many steps as there are nodes is enough for any path without a circle.
        for _ in 0..=flow.nodes.len() {
            match flow.nodes.get(at) {
                Some(Node::Hours { hours, open, closed }) => {
                    let is_open = hours.is_open(jiff::Timestamp::now(), &self.server.zone);
                    tracing::info!(call_id = %self.id, is_open, "opening hours");
                    at = if is_open { open } else { closed };
                }
                Some(Node::Caller { numbers, yes, no }) => {
                    let known = numbers.iter().any(|n| rules::matches(n, &self.caller.who.number, &self.server.cfg.default_cc));
                    at = if known { yes } else { no };
                }
                Some(Node::Play { object_id, next }) => {
                    if let Err(next) = self.announce(*object_id).await {
                        return next;
                    }
                    at = next;
                }
                Some(Node::Goto(dest)) => return Next::Go(Dest::parse(dest)),
                None => break,
            }
        }
        self.unobtainable(482, "Loop Detected", Outcome::Failed("LOOP")).await
    }

    /// Play a stored recording to the caller.
    pub(super) async fn announce(&mut self, object: Uuid) -> Result<(), Next> {
        let g = self.answer().await?;
        match self.server.svc.objects.get_bytes(self.server.cfg.tenant, object).await {
            // Announcements are kept as μ-law.
            Ok((_, bytes)) => self.play(&g711::transcode_ulaw(&bytes, g)).await,
            Err(e) => {
                tracing::warn!(error = %e, %object, "announcement missing");
                Ok(())
            }
        }
    }
}

/// Two short tones: it worked.
fn confirmation(g: G711) -> Vec<u8> {
    let mut a = g711::beep(120, g);
    a.extend(g711::transcode_ulaw(&[0xff; 640], g));
    a.extend(g711::beep(120, g));
    a.extend(g711::transcode_ulaw(&[0xff; 1600], g));
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_codes() {
        assert_eq!(read_code("*72201"), Some((Code::Forward(ForwardMode::Always), "201")));
        assert_eq!(read_code("*78"), Some((Code::DoNotDisturb(true), "")));
        assert_eq!(read_code("*7812"), None);
        assert_eq!(read_code("*703"), Some((Code::Park, "3")));
        assert_eq!(read_code("*80201"), Some((Code::Intercom, "201")));
        assert_eq!((read_code("*8"), read_code("*81"), read_code("*80")), (Some((Code::PickUpGroup, "")), None, None));
        assert_eq!(read_code("**201"), Some((Code::PickUp, "201")));
        assert!(!is_code("*97") && !is_code("200"));
    }
}
