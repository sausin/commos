//! Events as they happen, over Server-Sent Events (`/v1/events`) and WebSocket (`/v1/stream`), and
//! the contract itself: `/v1/openapi.json` and `/v1/events/schemas`.
//!
//! Both streams carry the caller's tenant's events only, all of them or just those in `?types=`.

use std::convert::Infallible;
use std::sync::OnceLock;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use super::auth::TenantContext;
use super::problem::Problem;
use crate::bus::EventJson;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/events", get(events))
        .route("/stream", get(stream))
        .route("/openapi.json", get(openapi))
        .route("/events/schemas", get(schemas))
}

#[derive(Deserialize)]
struct Wanted {
    /// Names of events, separated by commas.
    types: Option<String>,
}

/// Which events somebody is to be sent.
struct Filter {
    tenant: String,
    types: Vec<String>,
}

impl Filter {
    fn new(t: &TenantContext, w: Wanted) -> Filter {
        let types = w.types.unwrap_or_default();
        let types = types.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        Filter { tenant: t.tenant_id.to_string(), types }
    }

    fn wants(&self, e: &Value) -> bool {
        e["tenant_id"] == self.tenant.as_str()
            && (self.types.is_empty() || self.types.iter().any(|t| e["type"] == t.as_str()))
    }
}

fn sse(e: &Value) -> Result<Event, Infallible> {
    let id = e["id"].as_str().unwrap_or_default();
    Ok(Event::default().id(id).data(e.to_string()))
}

/// A client that comes back with `Last-Event-ID` is first sent what it missed, as far as we still
/// have it.
async fn events(
    State(st): State<AppState>,
    t: TenantContext,
    Query(w): Query<Wanted>,
    headers: HeaderMap,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let wanted = Filter::new(&t, w);
    let live = st.bus.subscribe();
    let last = headers.get("last-event-id").and_then(|v| v.to_str().ok());
    let mut missed = last.map(|id| st.recent.since(id)).unwrap_or_default();
    missed.retain(|e| wanted.wants(e));
    // What has just been published can be in both.
    let already: Vec<Value> = missed.iter().rev().take(16).map(|e| e["id"].clone()).collect();
    let live = BroadcastStream::new(live).filter_map(move |e: Result<EventJson, _>| {
        let e = e.ok()?;
        (wanted.wants(&e) && !already.contains(&e["id"])).then(|| sse(&e))
    });
    let missed: Vec<_> = missed.iter().map(|e| sse(e)).collect();
    Sse::new(tokio_stream::iter(missed).chain(live)).keep_alive(KeepAlive::default())
}

async fn stream(
    State(st): State<AppState>,
    t: TenantContext,
    Query(w): Query<Wanted>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let wanted = Filter::new(&t, w);
    let mut live = st.bus.subscribe();
    upgrade.on_upgrade(move |mut socket| async move {
        let mut check = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            let say = tokio::select! {
                e = live.recv() => match e {
                    Ok(e) if wanted.wants(&e) => Message::Text(e.to_string()),
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                },
                // Nothing they say means anything here, but we need to hear them leave.
                m = socket.recv() => match m {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                    Some(Ok(_)) => continue,
                },
                _ = check.tick() => Message::Ping(Vec::new()),
            };
            if socket.send(say).await.is_err() {
                return;
            }
        }
    })
}

// --- the contract --------------------------------------------------------------------------------

/// `{"entities/Call": {…}, "events/CallEnded": {…}, "common": {…}, …}`, put together by `build.rs`.
const SCHEMAS: &str = include_str!(concat!(env!("OUT_DIR"), "/schemas.json"));
const OPENAPI: &str = include_str!("../../../../../contracts/openapi/commos.openapi.yaml");

fn read_schemas() -> Map<String, Value> {
    serde_json::from_str(SCHEMAS).unwrap_or_default()
}

/// Point every `$ref` to a schema file at the same schema within the document instead.
fn localise(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("$id");
            o.remove("$schema");
            for (k, v) in o.iter_mut() {
                match v {
                    Value::String(r) if k == "$ref" && r.contains(".schema.json") => {
                        let (file, inside) = r.split_once('#').unwrap_or((r, ""));
                        let name = file.rsplit('/').next().unwrap_or(file).trim_end_matches(".schema.json");
                        *r = format!("#/components/schemas/{name}{inside}");
                    }
                    v => localise(v),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(localise),
        _ => {}
    }
}

fn build_openapi() -> Result<String, String> {
    let mut doc: Value = serde_yaml::from_str(OPENAPI).map_err(|e| e.to_string())?;
    let schemas = doc["components"]["schemas"].take();
    let mut schemas = schemas.as_object().cloned().unwrap_or_default();
    for (name, schema) in read_schemas() {
        if let Some(name) = name.strip_prefix("entities/").or(Some(&*name).filter(|n| !n.contains('/'))) {
            schemas.insert(name.to_string(), schema);
        }
    }
    doc["components"]["schemas"] = Value::Object(schemas);
    localise(&mut doc);
    Ok(doc.to_string())
}

fn served(text: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}

async fn openapi(_: TenantContext) -> Result<Response, Problem> {
    static DOC: OnceLock<Result<String, String>> = OnceLock::new();
    DOC.get_or_init(build_openapi).as_deref().map(served).map_err(Problem::internal)
}

/// Every type of event, with its schema.
async fn schemas(_: TenantContext) -> Response {
    static DOC: OnceLock<String> = OnceLock::new();
    served(DOC.get_or_init(|| {
        let all = read_schemas().into_iter();
        let events: Map<_, _> = all.filter_map(|(k, v)| Some((k.strip_prefix("events/")?.to_string(), v))).collect();
        json!(events).to_string()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `$ref` within a document leads somewhere.
    fn check(v: &Value, root: &Value) {
        match v {
            Value::Object(o) => o.iter().for_each(|(k, v)| match v {
                Value::String(r) if k == "$ref" => {
                    let at = r.strip_prefix('#').unwrap_or_else(|| panic!("{r} is elsewhere"));
                    assert!(root.pointer(at).is_some(), "{r} leads nowhere");
                }
                v => check(v, root),
            }),
            Value::Array(a) => a.iter().for_each(|v| check(v, root)),
            _ => {}
        }
    }

    #[test]
    fn the_contract_is_whole() {
        let doc: Value = serde_json::from_str(&build_openapi().unwrap()).unwrap();
        check(&doc, &doc);
        assert!(doc["paths"]["/calls"].is_object());
        let events = read_schemas().keys().filter(|k| k.starts_with("events/")).count();
        assert!(events > 60, "{events}");
    }

    #[test]
    fn only_ones_own_events() {
        let f = |types: &str| Filter { tenant: "a".into(), types: types.split_terminator(',').map(str::to_string).collect() };
        let e = json!({"tenant_id": "a", "type": "CallEnded"});
        assert!(f("").wants(&e) && f("CallEnded,X").wants(&e) && !f("X").wants(&e));
        assert!(!f("").wants(&json!({"tenant_id": "b", "type": "CallEnded"})));
    }
}
