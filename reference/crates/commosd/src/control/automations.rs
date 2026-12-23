//! Whenever this happens, do that: the [`Automation`]s an administrator has set up.
//!
//! ```json
//! {"trigger": {"event": "RegistrationLost", "where": {"extension": "200"}},
//!  "action":  {"kind": "email", "to": "me@example.com"}}
//! ```
//!
//! `where` compares fields of the event's data: with a value, or with `{"below": n}` or
//! `{"above": n}`. The actions are `email` (`to`, and `subject` if the usual one will not do),
//! `webhook` (`url`, and `secret_ref` to sign with) and `ai_job` (`job`, the kind of work, and
//! `consumer_key`).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use commos_core::common::Uuid;
use commos_core::entities::document::{Automation, Free};
use commos_core::events::platform::AutomationTriggered;
use serde_json::Value;
use tokio::sync::watch;

use super::cache::Cached;
use super::routing::Routing;
use super::smtp::{self, Email, SmtpTransport};
use super::webhook_delivery;
use crate::bus::{EventBus, EventJson};
use crate::config::SecretRef;
use crate::store::{all_documents, Store};

/// Emails one automation may send in an hour. Something that keeps happening should not fill
/// anybody's inbox, or get the sender blocked.
const EMAILS_PER_HOUR: usize = 20;

#[derive(Clone)]
pub struct Automations {
    store: Arc<dyn Store>,
    routing: Routing,
    pub mailer: Option<Arc<SmtpTransport>>,
    pub cache: Cached<Automation>,
}

/// Events that come of automations and the like, which must not set off more of them.
fn is_ours(event: &str) -> bool {
    event.starts_with("AIJob") || matches!(event, "AutomationTriggered" | "AuditEntryRecorded" | "WebhookDelivered" | "WebhookDeliveryFailed")
}

fn text<'a>(from: &'a Free, field: &str) -> &'a str {
    from.get(field).and_then(Value::as_str).map(str::trim).unwrap_or_default()
}

/// What is wrong with an automation, if anything is.
pub fn problem(a: &Automation, can_email: bool) -> Option<String> {
    let event = text(&a.trigger, "event");
    if event.is_empty() {
        return Some("trigger.event must name an event, such as RegistrationLost".into());
    }
    if is_ours(event) {
        return Some(format!("{event} cannot set off an automation: it could go on for ever"));
    }
    if a.trigger.get("where").is_some_and(|w| !w.is_object()) {
        return Some("trigger.where must be an object".into());
    }
    match text(&a.action, "kind") {
        "email" => {
            let to = text(&a.action, "to");
            let one = |to: &str| to.trim().split_once('@').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty());
            if to.chars().any(char::is_control) || !to.split(',').all(one) {
                return Some("action.to must be an email address".into());
            }
            (!can_email).then(|| "email is not set up: add an `smtp:` section to pbx.yaml first".into())
        }
        "webhook" => webhook_delivery::parse_target(text(&a.action, "url")).err().map(|e| e.to_string()),
        "ai_job" if text(&a.action, "job").is_empty() => Some("action.job must say what kind of work it is".into()),
        "ai_job" => None,
        _ => Some("action.kind must be email, webhook or ai_job".into()),
    }
}

fn applies(a: &Automation, event: &Value) -> bool {
    if !a.enabled || event["type"].as_str() != Some(text(&a.trigger, "event")) {
        return false;
    }
    let conditions = a.trigger.get("where").and_then(Value::as_object);
    conditions.into_iter().flatten().all(|(field, want)| {
        let is = &event["data"][field];
        let limit = |k: &str| want.get(k).and_then(Value::as_f64);
        match (limit("below"), limit("above"), is.as_f64()) {
            (None, None, _) => is == want,
            (below, above, Some(is)) => below.is_none_or(|b| is < b) && above.is_none_or(|a| is > a),
            _ => false,
        }
    })
}

impl Automations {
    pub fn new(store: Arc<dyn Store>, routing: Routing, mailer: Option<Arc<SmtpTransport>>) -> Automations {
        Automations { store, routing, mailer, cache: Cached::default() }
    }

    pub async fn run(self, bus: EventBus, mut shutdown: watch::Receiver<bool>) {
        use tokio::sync::broadcast::error::RecvError;
        let mut rx = bus.subscribe();
        let mut sent = HashMap::new();
        loop {
            tokio::select! {
                _ = shutdown.changed() => if *shutdown.borrow() { return },
                event = rx.recv() => match event {
                    Ok(event) => self.consider(event, &mut sent).await,
                    Err(RecvError::Lagged(n)) => tracing::warn!(skipped = n, "automations fell behind; some events were not looked at"),
                    Err(RecvError::Closed) => return,
                }
            }
        }
    }

    async fn consider(&self, event: EventJson, sent: &mut HashMap<Uuid, VecDeque<Instant>>) {
        let id = |k: &str| event[k].as_str().and_then(|s| Uuid::parse(s).ok());
        let Some(tenant) = id("tenant_id").filter(|_| !is_ours(event["type"].as_str().unwrap_or_default())) else { return };
        let all = match self.cache.get(tenant, || all_documents(&*self.store, tenant)).await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the automations");
                return;
            }
        };
        for a in all.iter().filter(|a| applies(a, &event)) {
            if text(&a.action, "kind") == "email" {
                let sent = sent.entry(a.base.id).or_default();
                while sent.front().is_some_and(|t| t.elapsed() > Duration::from_secs(3600)) {
                    sent.pop_front();
                }
                if sent.len() >= EMAILS_PER_HOUR {
                    tracing::warn!(automation = %a.base.id, "too many emails in an hour; not sending another");
                    continue;
                }
                sent.push_back(Instant::now());
            }
            let triggered = AutomationTriggered { automation_id: a.base.id, trigger_event_id: id("id") };
            if let Err(e) = self.routing.note(tenant, triggered).await {
                tracing::warn!(error = %e, "cannot record that an automation was set off");
            }
            let (this, a, event) = (self.clone(), a.clone(), event.clone());
            tokio::spawn(async move {
                match this.act(tenant, &a, &event).await {
                    Ok(()) => tracing::info!(automation = %a.base.id, "automation done"),
                    Err(error) => tracing::error!(automation = %a.base.id, %error, "automation failed"),
                }
            });
        }
    }

    async fn act(&self, tenant: Uuid, a: &Automation, event: &Value) -> Result<(), String> {
        match text(&a.action, "kind") {
            "email" => {
                let mailer = self.mailer.as_ref().ok_or("email is not set up")?;
                let what = self.describe(tenant, event).await;
                let subject = match text(&a.action, "subject") {
                    "" => what.clone(),
                    s => s.to_string(),
                };
                let email = Email {
                    to: text(&a.action, "to").split(',').map(|s| s.trim().to_string()).collect(),
                    subject,
                    text_body: format!("{what}\n\nWhen: {}\n", event["time"].as_str().unwrap_or("-")),
                    attachment: None,
                };
                smtp::send(mailer, &email).await.map_err(|e| e.to_string())
            }
            "webhook" => {
                let secret = match text(&a.action, "secret_ref") {
                    "" => None,
                    uri => Some(SecretRef { ref_uri: uri.into() }.resolve().map_err(|e| e.to_string())?),
                };
                let body = serde_json::to_vec(event).map_err(|e| e.to_string())?;
                let r = webhook_delivery::deliver(text(&a.action, "url"), secret.as_deref(), &body).await;
                match r.map_err(|e| e.to_string())?.status_code {
                    200..=299 => Ok(()),
                    code => Err(format!("HTTP {code}")),
                }
            }
            _ => {
                let mut refs = vec![event["id"].as_str().unwrap_or_default().to_string()];
                refs.extend(event["data"]["object_id"].as_str().map(str::to_string));
                let consumer = Some(text(&a.action, "consumer_key").to_string()).filter(|c| !c.is_empty());
                let queued = super::ai_jobs::queue(&self.routing, tenant, text(&a.action, "job").into(), consumer, refs).await;
                queued.map(|_| ()).map_err(|e| e.to_string())
            }
        }
    }

    /// An event in words.
    async fn describe(&self, tenant: Uuid, event: &Value) -> String {
        let data = &event["data"];
        let s = |k: &str| data[k].as_str().unwrap_or("?").to_string();
        let id = |k: &str| data[k].as_str().and_then(|s| Uuid::parse(s).ok());
        let kind = event["type"].as_str().unwrap_or_default();
        let call = match id("call_id") {
            Some(c) => self.store.get_call(tenant, c).await.ok().flatten(),
            None => None,
        };
        let number = |uri: &str| {
            let uri = uri.trim_start_matches("sip:");
            uri.split('@').next().unwrap_or(uri).to_string()
        };
        let who = call.map(|c| (number(&c.from_ref), number(&c.to_ref)));
        let who = who.map_or_else(|| "a call".into(), |(from, to)| format!("a call from {from} to {to}"));
        let line = match id("gateway_id") {
            Some(g) => match self.store.get_gateway(tenant, g).await.ok().flatten() {
                Some(g) => self.store.get_carrier(tenant, g.carrier_id).await.ok().flatten().map(|c| c.name),
                None => None,
            },
            None => None,
        };
        let line = line.unwrap_or_else(|| "an outside line".into());
        match kind {
            "RegistrationLost" => format!("Phone {} is off line", s("extension")),
            "RegistrationSucceeded" => format!("Phone {} is on line", s("extension")),
            "GatewayOffline" => format!("Outside line down: {line}"),
            "GatewayRecovered" => format!("Outside line working again: {line}"),
            "CallStarted" if data["emergency"] == true => {
                format!("EMERGENCY CALL: {} dialled {}", number(&s("from_ref")), number(&s("to_ref")))
            }
            "CallNoAnswer" => format!("Not answered: {who}"),
            "CallFailed" | "CallRejected" => format!("Did not go through: {who} ({})", s("cause")),
            "VoicemailReceived" => format!("New voicemail from {who}"),
            "MediaQualityReported" => format!("Poor sound on {who}: {}% lost", data["packet_loss"]),
            "AuthenticationFailed" => "Somebody entered a wrong PIN".into(),
            "ExportReady" => "An export is ready".into(),
            other => format!("{other}: {}", event["subject"].as_str().unwrap_or_default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use commos_core::common::EntityBase;
    use serde_json::json;

    fn automation(trigger: Value, action: Value) -> Automation {
        let o = |v: Value| v.as_object().unwrap().clone();
        Automation { base: EntityBase::new(Uuid::now_v7()), trigger: o(trigger), action: o(action), enabled: true }
    }

    #[test]
    fn applies_when_every_condition_holds() {
        let event = json!({"type": "MediaQualityReported", "data": {"mos": 2.1, "call_id": "x"}});
        let on = |w| applies(&automation(json!({"event": "MediaQualityReported", "where": w}), json!({})), &event);
        assert!(on(json!({})));
        assert!(on(json!({"mos": {"below": 3}})));
        assert!(!on(json!({"mos": {"below": 2}})));
        assert!(!on(json!({"mos": {"above": 1, "below": 2}})));
        assert!(on(json!({"call_id": "x"})));
        assert!(!on(json!({"call_id": "x", "missing": true})));
        assert!(!on(json!({"missing": {"below": 3}})));
        assert!(!applies(&automation(json!({"event": "CallEnded"}), json!({})), &event));
    }

    #[test]
    fn what_cannot_work_is_turned_down() {
        let p = |t, a| problem(&automation(t, a), true);
        let lost = || json!({"event": "RegistrationLost"});
        assert!(p(lost(), json!({"kind": "email", "to": "a@b.c, d@e.f"})).is_none());
        assert!(p(lost(), json!({"kind": "email", "to": "a@b.c, "})).is_some());
        assert!(p(lost(), json!({"kind": "email", "to": "a@b.c\r\nBcc: x@y.z"})).is_some());
        assert!(p(lost(), json!({"kind": "webhook", "url": "ftp://x"})).is_some());
        assert!(p(lost(), json!({"kind": "webhook", "url": "http://example.com/x"})).is_none());
        assert!(p(json!({}), json!({"kind": "ai_job", "job": "TRANSCRIBE"})).is_some());
        assert!(p(json!({"event": "AIJobQueued"}), json!({"kind": "ai_job", "job": "TRANSCRIBE"})).is_some());
        let email = automation(lost(), json!({"kind": "email", "to": "a@b.c"}));
        assert!(problem(&email, false).unwrap().contains("smtp"));
    }
}
