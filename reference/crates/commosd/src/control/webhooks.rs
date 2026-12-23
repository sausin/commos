//! Webhooks — outbound delivery of the canonical event stream to registered HTTP endpoints
//! (Volume 5 §EVT-014). This is what turns the event spine into an integration platform:
//! an operator registers a `Webhook` (url + which event types + an optional signing secret),
//! and every matching event the outbox relays is POSTed to it, HMAC-signed.
//!
//! The dispatcher subscribes to the in-process [`EventBus`] — the same fan-out the relay
//! publishes to — so it inherits the transactional-outbox guarantee upstream (no event is
//! relayed unless its state change committed). Delivery itself is at-least-once best-effort:
//! each attempt emits a `WebhookDelivered` or `WebhookDeliveryFailed` event (which flows back
//! through the outbox), and those delivery-result events are **not** themselves delivered to
//! webhooks, so there is no feedback loop. Each endpoint has a queue of its own, and gets an event up
//! to four times over about a minute before it is given up on.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use commos_core::common::Uuid;
use commos_core::entities::webhook::Webhook;
use commos_core::event::{Correlation, Envelope};
use commos_core::events::webhook_delivered::WebhookDelivered;
use commos_core::events::webhook_delivery_failed::WebhookDeliveryFailed;
use tokio::sync::{mpsc, watch};

use crate::bus::{EventBus, EventJson};
use crate::config::SecretRef;
use crate::control::cache::Cached;
use crate::control::webhook_delivery::{self, DeliveryError};
use crate::relay::RelaySignal;
use crate::store::{Store, StoreError, Tx};

/// The Webhook management service (create / list / delete). Held on `AppState`.
#[derive(Clone)]
pub struct WebhookService {
    store: Arc<dyn Store>,
    signal: RelaySignal,
    /// What the dispatcher works from; dropped when something changes.
    pub cache: Cached<Webhook>,
}

impl WebhookService {
    pub fn new(store: Arc<dyn Store>, signal: RelaySignal) -> Self {
        WebhookService { store, signal, cache: Cached::default() }
    }

    /// Register a webhook subscription.
    pub async fn create(
        &self,
        tenant: Uuid,
        url: String,
        event_types: Vec<String>,
        secret_ref: Option<String>,
    ) -> Result<Webhook, StoreError> {
        let mut w = Webhook::new(tenant, url, event_types);
        w.secret_ref = secret_ref;
        self.store
            .commit(Tx { webhooks: vec![w.clone()], ..Default::default() })
            .await?;
        self.signal.wake();
        Ok(w)
    }

    pub async fn list(
        &self,
        tenant: Uuid,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<crate::store::Page<Webhook>, StoreError> {
        self.store.list_webhooks(tenant, limit, cursor).await
    }

    pub async fn delete(&self, tenant: Uuid, id: Uuid) -> Result<bool, StoreError> {
        self.store.delete_webhook(tenant, id).await
    }
}

/// True when this event type is a webhook-delivery *result* — never re-delivered, so a
/// delivery result cannot trigger another delivery.
fn is_delivery_result(event_type: &str) -> bool {
    matches!(event_type, "WebhookDelivered" | "WebhookDeliveryFailed")
}

/// Whether a webhook subscribed to `subscribed` types wants an event of `event_type`.
/// `"*"` subscribes to everything.
fn wants(subscribed: &[String], event_type: &str) -> bool {
    subscribed.iter().any(|t| t == "*" || t == event_type)
}

/// Outcome of resolving a webhook's signing secret.
enum SecretResolution {
    /// No secret is configured — the operator opted out of signing; deliver unsigned.
    Unsigned,
    /// The configured secret resolved.
    Secret(String),
    /// A secret IS configured but its reference could not be resolved. We must **not** fall back
    /// to sending unsigned (a fail-open receiver would then accept a forgeable payload), so the
    /// delivery is refused and recorded as a failure.
    Unresolvable,
}

/// Resolve a webhook's signing secret from its reference (`env://`/`file://`), if set.
fn resolve_secret(secret_ref: &Option<String>) -> SecretResolution {
    let Some(uri) = secret_ref.as_ref() else {
        return SecretResolution::Unsigned;
    };
    match (SecretRef { ref_uri: uri.clone() }).resolve() {
        Ok(s) => SecretResolution::Secret(s),
        Err(e) => {
            tracing::warn!(error = %e, "webhook signing secret did not resolve; refusing to deliver unsigned");
            SecretResolution::Unresolvable
        }
    }
}

/// How long to wait before each further try at an endpoint that did not take an event.
const RETRY_AFTER: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(10), Duration::from_secs(60)];
/// Events waiting for one endpoint. More than this and it is not keeping up, or not there.
const WAITING: usize = 1000;
/// How long an endpoint's queue is kept with nothing in it.
const IDLE: Duration = Duration::from_secs(60);

/// Sends events out: to each endpoint in order, and none held up by another that is slow.
struct Dispatcher {
    store: Arc<dyn Store>,
    signal: RelaySignal,
    hooks: Cached<Webhook>,
    queues: HashMap<Uuid, mpsc::Sender<(Webhook, EventJson)>>,
}

impl Dispatcher {
    async fn dispatch(&mut self, event: &EventJson) {
        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if event_type.is_empty() || is_delivery_result(event_type) {
            return;
        }
        let Some(tenant) = event.get("tenant_id").and_then(|v| v.as_str()).and_then(|s| Uuid::parse(s).ok()) else {
            return;
        };
        let store = self.store.clone();
        let hooks = match self.hooks.get(tenant, || all_webhooks(store, tenant)).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "listing webhooks for delivery failed");
                return;
            }
        };
        for w in hooks.iter().filter(|w| w.active && wants(&w.event_types, event_type)) {
            let mut item = (w.clone(), event.clone());
            // At most twice: the queue may just have been put away.
            for _ in 0..2 {
                let queue = self.queues.entry(w.base.id).or_insert_with(|| {
                    let (tx, rx) = mpsc::channel(WAITING);
                    tokio::spawn(work(self.store.clone(), self.signal.clone(), rx));
                    tx
                });
                match queue.try_send(item) {
                    Ok(()) => break,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        tracing::warn!(url = %w.url, event_type, "webhook is not keeping up; event not delivered");
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(back)) => {
                        self.queues.remove(&w.base.id);
                        item = back;
                    }
                }
            }
        }
    }
}

async fn all_webhooks(store: Arc<dyn Store>, tenant: Uuid) -> Result<Vec<Webhook>, StoreError> {
    let (mut all, mut cursor) = (Vec::new(), None);
    loop {
        let page = store.list_webhooks(tenant, 200, cursor).await?;
        all.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(all);
        }
    }
}

/// Deliver what is queued for one endpoint, until there has been nothing for a while.
async fn work(store: Arc<dyn Store>, signal: RelaySignal, mut queue: mpsc::Receiver<(Webhook, EventJson)>) {
    loop {
        let item = match tokio::time::timeout(IDLE, queue.recv()).await {
            Ok(item) => item,
            Err(_) => {
                queue.close();
                queue.recv().await
            }
        };
        let Some((w, event)) = item else { return };
        deliver(&store, &signal, &w, &event).await;
    }
}

/// Deliver an event to a webhook, trying again if it does not work, and record how it went.
async fn deliver(store: &Arc<dyn Store>, signal: &RelaySignal, w: &Webhook, event: &EventJson) {
    let tenant = w.base.tenant_id;
    let event_id = event.get("id").and_then(|v| v.as_str()).and_then(|s| Uuid::parse(s).ok()).unwrap_or_else(Uuid::now_v7);
    let Ok(body) = serde_json::to_vec(event.as_ref()) else { return };
    let mut attempt = 1;
    let outcome = loop {
        let secret = match resolve_secret(&w.secret_ref) {
            SecretResolution::Unsigned => None,
            SecretResolution::Secret(s) => Some(s),
            SecretResolution::Unresolvable => {
                // Fail closed: record a failure and skip the delivery rather than send unsigned.
                let why = "signing secret configured but could not be resolved; delivery refused";
                break webhook_failed_event(tenant, w, event_id, attempt, why);
            }
        };
        let result = webhook_delivery::deliver(&w.url, secret.as_deref(), &body).await;
        let again = match &result {
            // It understood and does not want it; it will not want it later either.
            Ok(d) => d.status_code >= 500 || matches!(d.status_code, 408 | 429),
            Err(DeliveryError::UnsupportedScheme(_) | DeliveryError::InvalidUrl(_) | DeliveryError::Blocked) => false,
            Err(_) => true,
        };
        match RETRY_AFTER.get(attempt as usize - 1).filter(|_| again) {
            Some(wait) => tokio::time::sleep(*wait).await,
            None => break build_result_event(tenant, w, event_id, attempt, &result),
        }
        attempt += 1;
    };
    // Record the delivery outcome through the outbox (at-least-once, EVT-014).
    if let Err(e) = store.commit(Tx { events: vec![outcome], ..Default::default() }).await {
        tracing::warn!(error = %e, "recording webhook delivery result failed");
    } else {
        signal.wake();
    }
}

/// Build the WebhookDelivered / WebhookDeliveryFailed envelope for one attempt. A 2xx is a
/// success; any other HTTP status or a transport error is a failure.
fn build_result_event(
    tenant: Uuid,
    w: &Webhook,
    delivered_event_id: Uuid,
    attempt: u32,
    result: &Result<webhook_delivery::Delivered, DeliveryError>,
) -> serde_json::Value {
    let ctx = Correlation::root(tenant);
    match result {
        Ok(d) if (200..300).contains(&d.status_code) => Envelope::new(
            WebhookDelivered {
                webhook_id: w.base.id,
                delivered_event_id,
                status_code: d.status_code,
                attempt,
                duration_ms: d.duration_ms,
            },
            &ctx,
            format!("{}:{}:WebhookDelivered", w.base.id, delivered_event_id),
        )
        .to_json(),
        Ok(d) => Envelope::new(
            WebhookDeliveryFailed {
                webhook_id: w.base.id,
                delivered_event_id,
                attempt,
                error: format!("HTTP {}", d.status_code),
            },
            &ctx,
            format!("{}:{}:WebhookDeliveryFailed", w.base.id, delivered_event_id),
        )
        .to_json(),
        Err(e) => webhook_failed_event(tenant, w, delivered_event_id, attempt, &e.to_string()),
    }
}

/// Build a `WebhookDeliveryFailed` envelope with an explicit error string. Shared by the
/// transport/HTTP failure path and the fail-closed "secret unresolvable" refusal.
fn webhook_failed_event(
    tenant: Uuid,
    w: &Webhook,
    delivered_event_id: Uuid,
    attempt: u32,
    error: &str,
) -> serde_json::Value {
    let ctx = Correlation::root(tenant);
    Envelope::new(
        WebhookDeliveryFailed {
            webhook_id: w.base.id,
            delivered_event_id,
            attempt,
            error: error.to_string(),
        },
        &ctx,
        format!("{}:{}:WebhookDeliveryFailed", w.base.id, delivered_event_id),
    )
    .to_json()
}

/// Run the webhook dispatcher: subscribe to the bus and deliver each event to matching
/// webhooks until shutdown. Spawned once from `main`.
pub async fn run(
    store: Arc<dyn Store>,
    signal: RelaySignal,
    hooks: Cached<Webhook>,
    bus: EventBus,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut rx = bus.subscribe();
    let mut dispatcher = Dispatcher { store, signal, hooks, queues: HashMap::new() };
    tracing::info!("webhook dispatcher started");
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
            recv = rx.recv() => match recv {
                Ok(event) => dispatcher.dispatch(&event).await,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(skipped = n, "webhook dispatcher lagged; some events not delivered");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
    tracing::info!("webhook dispatcher stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    #[test]
    fn wants_matches_wildcard_and_exact() {
        assert!(wants(&["*".into()], "CallStarted"));
        assert!(wants(&["CallStarted".into(), "CallEnded".into()], "CallEnded"));
        assert!(!wants(&["CallStarted".into()], "MessageSent"));
    }

    #[test]
    fn delivery_results_are_not_redelivered() {
        assert!(is_delivery_result("WebhookDelivered"));
        assert!(is_delivery_result("WebhookDeliveryFailed"));
        assert!(!is_delivery_result("CallStarted"));
    }

    #[tokio::test]
    async fn create_list_delete_roundtrip() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let svc = WebhookService::new(store.clone(), RelaySignal::new());
        let t = Uuid::now_v7();
        let w = svc
            .create(t, "http://localhost:9/hook".into(), vec!["*".into()], None)
            .await
            .unwrap();
        assert!(w.active);
        assert_eq!(svc.list(t, 50, None).await.unwrap().items.len(), 1);
        assert!(svc.delete(t, w.base.id).await.unwrap());
        assert!(svc.list(t, 50, None).await.unwrap().items.is_empty());
    }
}
