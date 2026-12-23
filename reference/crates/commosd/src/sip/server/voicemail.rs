//! Leaving messages, listening to them, and the lamps that say there are some.

use super::*;
use super::call::{Call, Next};
use crate::control::registrations::Registration;
use crate::control::routing::Outcome;
use crate::sip::g711::{self, G711};
use crate::sip::ivr;

/// Cap a message at two minutes, so an abandoned line can't record forever.
const MESSAGE_MAX: Duration = Duration::from_secs(120);
/// How long the listening menu waits after each message for a key (7 delete / 9 save / # next).
const MENU_TIMEOUT: Duration = Duration::from_secs(6);

impl Call {
    /// Take a message for `mailbox`, or for whoever was dialled.
    pub(super) async fn take_message(&mut self, mailbox: Option<String>) -> Result<(), Next> {
        if !self.server.cfg.voicemail_enabled {
            return Err(self.unobtainable(480, "Temporarily Unavailable", Outcome::NoAnswer).await);
        }
        let g = self.answer().await?;
        let mut greeting = self.prompt("vm-intro", g).await.unwrap_or_default();
        greeting.extend(g711::beep(250, g));
        self.play(&greeting).await?;
        self.record_message(mailbox, g).await
    }

    /// The person called pressed Decline: say so, and offer to take a message.
    pub(super) async fn declined(&mut self, number: String) -> Next {
        // "I'm sorry; nobody is available to take your call. Press one — please leave a message."
        // Each piece is optional, and a tone closes it, so there is a cue with no sounds installed.
        const PIECES: [&str; 5] = ["im-sorry", "vm-nobodyavail", "vm-press", "digits/1", "vm-leavemsg"];
        let g = match self.answer().await {
            Ok(g) => g,
            Err(next) => return next,
        };
        let mut announcement = Vec::new();
        for piece in PIECES {
            announcement.extend(self.prompt(piece, g).await.unwrap_or_default());
        }
        announcement.extend(g711::beep(200, g));
        match self.ask(&announcement, Duration::from_secs(6)).await {
            Err(next) => next,
            Ok(Some('1')) if self.server.cfg.voicemail_enabled => {
                let done = async {
                    self.play(&g711::beep(250, g)).await?;
                    self.record_message(Some(number), g).await
                };
                done.await.err().unwrap_or(Next::End(Outcome::Ended("NORMAL")))
            }
            Ok(_) => Next::End(Outcome::Ended("NORMAL")),
        }
    }

    async fn record_message(&mut self, mailbox: Option<String>, g: G711) -> Result<(), Next> {
        let mailbox = mailbox.unwrap_or_else(|| self.dialled.clone());
        let mut audio = Vec::new();
        let me = self.caller.dialog.id;
        let te = self.caller.te_pt;
        let recording = ivr::record(&mut self.caller.media, g, te, &mut audio, MESSAGE_MAX);
        // Hanging up is how a message normally ends, so keep it either way.
        let ended = self.inbox.during(me, recording).await;
        if audio.is_empty() {
            tracing::info!(call_id = %self.id, %mailbox, "voicemail: nothing recorded after the tone");
            return ended;
        }
        let vm = &self.server.svc.voicemails;
        match vm.save(self.server.cfg.tenant, self.id, Some(mailbox.clone()), &audio).await {
            Ok(vm) => {
                tracing::info!(call_id = %self.id, voicemail_id = %vm.base.id, bytes = audio.len(), %mailbox, "voicemail saved");
                self.server.show_waiting(&mailbox, false).await;
            }
            Err(e) => tracing::error!(error = %e, call_id = %self.id, %mailbox, "cannot save voicemail"),
        }
        ended
    }

    /// Play back a mailbox, asking which if not told.
    pub(super) async fn hear_messages(&mut self, mailbox: Option<String>) -> Result<(), Next> {
        let tenant = self.server.cfg.tenant;
        let g = self.answer().await?;
        let mailbox = match mailbox.filter(|m| !m.is_empty()) {
            Some(m) => m,
            None => {
                let which = self.prompt("vm-extension", g).await.unwrap_or_else(|| g711::beep(200, g));
                match self.ask_number(&which).await? {
                    Some(m) => m,
                    None => return Ok(()),
                }
            }
        };
        let vms = self.server.svc.voicemails.clone();
        let msgs = match vms.list_for_mailbox(tenant, &mailbox).await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(error = %e, %mailbox, "cannot list voicemail");
                return Ok(());
            }
        };
        let new = msgs.iter().filter(|m| !m.read).count();
        tracing::info!(%mailbox, total = msgs.len(), new, "listening to voicemail");

        // "You have <n> message(s)."
        let mut count = self.prompt("vm-youhave", g).await.unwrap_or_default();
        for digit in new.to_string().chars() {
            count.extend(self.prompt(&format!("digits/{digit}"), g).await.unwrap_or_default());
        }
        let noun = if new == 1 { "vm-message" } else { "vm-messages" };
        count.extend(self.prompt(noun, g).await.unwrap_or_default());
        if count.is_empty() {
            count = g711::beep(200, g); // so the caller knows it is working
        }
        self.play(&count).await?;

        for vm in &msgs {
            let audio = match vms.get_audio(tenant, vm.base.id).await {
                Ok((_, raw)) => g711::transcode_ulaw(&raw, g),
                Err(e) => {
                    tracing::warn!(error = %e, voicemail_id = %vm.base.id, "voicemail audio is missing");
                    continue;
                }
            };
            // A key during the message acts on it at once.
            if self.ask(&audio, MENU_TIMEOUT).await? == Some('7') {
                match vms.delete(tenant, vm.base.id).await {
                    Ok(()) => {
                        if let Some(p) = self.prompt("vm-deleted", g).await {
                            self.play(&p).await?;
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "cannot delete voicemail"),
                }
            } else if let Err(e) = vms.mark_read(tenant, vm.base.id).await {
                tracing::warn!(error = %e, "cannot mark voicemail heard");
            }
            self.server.show_waiting(&mailbox, false).await;
        }
        if let Some(p) = self.prompt("vm-nomore", g).await {
            self.play(&p).await?;
        }
        Ok(())
    }

    /// Ask for a number, ended with `#` or a pause.
    pub(super) async fn ask_number(&mut self, prompt: &[u8]) -> Result<Option<String>, Next> {
        let mut entered = String::new();
        let mut key = self.ask(prompt, Duration::from_secs(8)).await?;
        while let Some(k) = key {
            if k == '#' || entered.len() >= 20 {
                break;
            }
            if k.is_ascii_digit() || k == '*' {
                entered.push(k);
            }
            key = self.ask(&[], Duration::from_secs(4)).await?;
        }
        Ok((!entered.is_empty()).then_some(entered))
    }
}

impl SipServer {
    /// Set the message-waiting lamp on an extension's phones (RFC 3842). With `only_if_any`, stay
    /// quiet when there is nothing waiting: the phone has only just started and its lamp is off.
    pub(super) async fn show_waiting(self: &Arc<Self>, number: &str, only_if_any: bool) {
        let phones = self.phones(number).await;
        if phones.is_empty() {
            return; // told when it next registers
        }
        let (new, old) = match self.svc.voicemails.mailbox_summary(self.cfg.tenant, number).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, %number, "cannot count voicemail");
                return;
            }
        };
        if new == 0 && only_if_any {
            return;
        }
        for phone in phones {
            let server = self.clone();
            // In the background: a phone that ignores NOTIFY would otherwise hold up the caller.
            tokio::spawn(async move { server.send_waiting(&phone, new, old).await });
        }
    }

    async fn send_waiting(self: &Arc<Self>, phone: &Registration, new: u32, old: u32) {
        let Some(flow) = self.flow_to_phone(phone).await else { return };
        let waiting = if new > 0 { "yes" } else { "no" };
        // RFC 3842 §5: `Voice-Message: <new>/<old> (<new-urgent>/<old-urgent>)`.
        let body = format!(
            "Messages-Waiting: {waiting}\r\n\
             Message-Account: {}\r\n\
             Voice-Message: {new}/{old} (0/0)\r\n",
            phone.aor
        );
        let branch = message::branch();
        let notify = message::request(
            "NOTIFY",
            &phone.contact,
            &[
                ("Via", self.via(&flow, &branch)),
                ("From", format!("<sip:commos@{}>;tag={}", self.cfg.media_ip, message::rand_tag())),
                ("To", format!("<{}>", phone.aor)),
                ("Call-ID", format!("{}@{}", message::rand_tag(), self.cfg.media_ip)),
                ("Event", "message-summary".into()),
                ("Subscription-State", "active".into()),
                ("Contact", self.contact("commos", &flow)),
            ],
            Some(("application/simple-message-summary", &body)),
        );
        let answered = self.transact(&flow, &branch, &notify).await;
        tracing::debug!(phone = %phone.aor, new, old, status = ?answered.and_then(|r| r.status()), "message-waiting lamp");
    }
}
