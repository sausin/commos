//! Changing and ending things that are mostly made by the platform itself: calls, messages and the
//! channels and threads they are in, video rooms, agents, stored objects and webhooks.
//!
//! `DELETE` ends a thing rather than erasing it wherever it has a history (CMOS-04-API-002).

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{patch, post};
use axum::{Json, Router};
use commos_core::common::{EntityBase, Uuid};
use commos_core::entities::message::{Message, MessageState};
use commos_core::entities::object::Object;
use commos_core::entities::thread::{Thread, ThreadState};
use commos_core::entities::video_room::VideoRoom;
use commos_core::entities::webhook::Webhook;
use commos_core::event::{Correlation, Envelope, EventPayload};
use commos_core::events::platform::{MessageDelivered, MessageRead, ThreadClosed, VideoRoomEnded};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::calls::map_routing_err;
use super::documents::{failed, id_of, merge};
use super::problem::Problem;
use crate::control::agents::Agent;
use crate::state::AppState;
use crate::store::{StoreError, Tx};

type Fields = Json<Map<String, Value>>;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/channels/:id", patch(change_channel).delete(archive_channel))
        .route("/threads/:id", patch(change_thread).delete(close_thread))
        .route("/threads/:id/close", post(close_thread_now))
        .route("/messages/:id", patch(change_message).delete(take_back_message))
        .route("/video-rooms/:id", patch(change_video_room).delete(end_video_room))
        .route("/video-rooms/:id/end", post(end_video_room_now))
        .route("/agents/:id", patch(change_agent).delete(sign_out_agent))
        .route("/objects/:id", patch(change_object))
        .route("/webhooks/:id", patch(change_webhook))
        .route("/calls/:id", axum::routing::delete(end_call))
}

fn found<T>(r: Result<Option<T>, StoreError>, what: &str) -> Result<T, Problem> {
    r.map_err(failed)?.ok_or_else(|| Problem::not_found(format!("no such {what}")))
}

fn event<E: EventPayload>(tenant: Uuid, e: E) -> Value {
    let key = format!("{}:{}", e.subject(), E::TYPE);
    Envelope::new(e, &Correlation::root(tenant), key).to_json()
}

fn conflict(why: &str) -> Problem {
    Problem::new(StatusCode::CONFLICT, "illegal_state", why)
}

/// `now` with `changes` (a JSON Merge Patch) made to it, as its next version. Only the fields in
/// `may` can be changed.
fn changed<T: Serialize + DeserializeOwned>(
    now: &T,
    base: &EntityBase,
    headers: &HeaderMap,
    changes: Map<String, Value>,
    may: &[&str],
) -> Result<T, Problem> {
    if let Some(f) = changes.keys().find(|k| !may.contains(&k.as_str())) {
        return Err(Problem::bad_request(format!("{f} cannot be changed; these can: {}", may.join(", "))));
    }
    if let Some(v) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
        if v.trim().trim_matches('"') != base.version.to_string() {
            let now = format!("it is at version {} now", base.version);
            return Err(Problem::new(StatusCode::PRECONDITION_FAILED, "version_mismatch", now));
        }
    }
    let mut base = base.clone();
    base.touch();
    let mut fields = serde_json::to_value(now).map_err(|e| Problem::internal(e.to_string()))?;
    merge(&mut fields, Value::Object(changes));
    merge(&mut fields, serde_json::to_value(base).map_err(|e| Problem::internal(e.to_string()))?);
    serde_json::from_value(fields).map_err(|e| Problem::bad_request(e.to_string()))
}

async fn commit(st: &AppState, tx: Tx) -> Result<(), Problem> {
    st.routing.commit(tx).await.map_err(failed)
}

// --- messaging -----------------------------------------------------------------------------------

use commos_core::entities::channel::Channel;

async fn change_channel(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<Channel>, Problem> {
    let now = found(st.store.get_channel(t.tenant_id, id_of(&id)?).await, "channel")?;
    let next: Channel = changed(&now, &now.base, &h, c, &["name", "members"])?;
    commit(&st, Tx { channels: vec![next.clone()], ..Default::default() }).await?;
    Ok(Json(next))
}

async fn archive_channel(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let mut c = found(st.store.get_channel(t.tenant_id, id_of(&id)?).await, "channel")?;
    if c.archive() {
        commit(&st, Tx { channels: vec![c], ..Default::default() }).await?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn change_thread(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<Thread>, Problem> {
    let now = found(st.store.get_thread(t.tenant_id, id_of(&id)?).await, "thread")?;
    let next: Thread = changed(&now, &now.base, &h, c, &["subject"])?;
    commit(&st, Tx { threads: vec![next.clone()], ..Default::default() }).await?;
    Ok(Json(next))
}

async fn close(st: &AppState, tenant: Uuid, id: &str) -> Result<Thread, Problem> {
    let mut thread = found(st.store.get_thread(tenant, id_of(id)?).await, "thread")?;
    if thread.transition(ThreadState::Closed) {
        let closed = event(tenant, ThreadClosed { thread_id: thread.base.id });
        commit(st, Tx { threads: vec![thread.clone()], events: vec![closed], ..Default::default() }).await?;
    }
    Ok(thread)
}

async fn close_thread(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    close(&st, t.tenant_id, &id).await.map(|_| StatusCode::NO_CONTENT)
}

async fn close_thread_now(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<Thread>, Problem> {
    close(&st, t.tenant_id, &id).await.map(Json)
}

/// Correct a message, or say that it has been delivered or read.
async fn change_message(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<Message>, Problem> {
    let now = found(st.store.get_message(t.tenant_id, id_of(&id)?).await, "message")?;
    let next: Message = changed(&now, &now.base, &h, c, &["body", "attachments", "state"])?;
    let message_id = now.base.id;
    let mut events = Vec::new();
    if next.state != now.state {
        // Something read has been delivered, whether or not anybody said so.
        let skipped = now.state == MessageState::Sent && next.state == MessageState::Read;
        if !now.state.can_transition_to(next.state) && !skipped {
            return Err(conflict("a message goes from SENT to DELIVERED to READ, or to FAILED"));
        }
        if skipped || next.state == MessageState::Delivered {
            events.push(event(t.tenant_id, MessageDelivered { message_id }));
        }
        if next.state == MessageState::Read {
            let reader_ref = t.subject.map(|u| u.to_string());
            events.push(event(t.tenant_id, MessageRead { message_id, reader_ref }));
        }
    }
    commit(&st, Tx { messages: vec![next.clone()], events, ..Default::default() }).await?;
    Ok(Json(next))
}

/// Take back what a message said. That there was one stays on record.
async fn take_back_message(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let mut m = found(st.store.get_message(t.tenant_id, id_of(&id)?).await, "message")?;
    m.body = None;
    m.attachments.clear();
    m.base.touch();
    commit(&st, Tx { messages: vec![m], ..Default::default() }).await?;
    Ok(StatusCode::NO_CONTENT)
}

// --- video rooms ---------------------------------------------------------------------------------

async fn change_video_room(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<VideoRoom>, Problem> {
    let now = found(st.store.get_video_room(t.tenant_id, id_of(&id)?).await, "video room")?;
    let next: VideoRoom = changed(&now, &now.base, &h, c, &["name", "participants"])?;
    commit(&st, Tx { video_rooms: vec![next.clone()], ..Default::default() }).await?;
    Ok(Json(next))
}

async fn end_room(st: &AppState, tenant: Uuid, id: &str) -> Result<VideoRoom, Problem> {
    let mut room = found(st.store.get_video_room(tenant, id_of(id)?).await, "video room")?;
    let began = room.base.created_at.into_offset();
    if room.end() {
        let lasted = room.base.updated_at.into_offset() - began;
        let duration_ms = lasted.whole_milliseconds().max(0) as u64;
        let ended = event(tenant, VideoRoomEnded { room_id: room.base.id, duration_ms });
        commit(st, Tx { video_rooms: vec![room.clone()], events: vec![ended], ..Default::default() }).await?;
    }
    Ok(room)
}

async fn end_video_room(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    end_room(&st, t.tenant_id, &id).await.map(|_| StatusCode::NO_CONTENT)
}

async fn end_video_room_now(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<VideoRoom>, Problem> {
    end_room(&st, t.tenant_id, &id).await.map(Json)
}

// --- the rest ------------------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct AgentState {
    state: String,
}

async fn change_agent(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, Json(to): Json<AgentState>) -> Result<Json<Agent>, Problem> {
    let id = id_of(&id)?;
    st.agents.get(t.tenant_id, id).ok_or_else(|| Problem::not_found("no such agent"))?;
    st.agents.set_state(t.tenant_id, id, to.state).await.map(Json).map_err(failed)
}

async fn sign_out_agent(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    match st.agents.sign_out(t.tenant_id, id_of(&id)?).await.map_err(failed)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found("no such agent")),
    }
}

async fn change_object(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<Object>, Problem> {
    let now = found(st.store.get_object(t.tenant_id, id_of(&id)?).await, "object")?;
    let next: Object = changed(&now, &now.base, &h, c, &["content_type", "retention"])?;
    commit(&st, Tx { objects: vec![next.clone()], ..Default::default() }).await?;
    Ok(Json(next))
}

async fn change_webhook(State(st): State<AppState>, admin: AdminContext, Path(id): Path<String>, h: HeaderMap, Json(c): Fields) -> Result<Json<Webhook>, Problem> {
    let now = found(st.store.get_webhook(admin.tenant_id, id_of(&id)?).await, "webhook")?;
    let next: Webhook = changed(&now, &now.base, &h, c, &["url", "event_types", "active", "secret_ref"])?;
    super::webhooks::check_url(&next.url)?;
    commit(&st, Tx { webhooks: vec![next.clone()], ..Default::default() }).await?;
    Ok(Json(next))
}

/// Hang up. The record of the call stays.
async fn end_call(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    st.routing.hangup(t.tenant_id, id_of(&id)?, Some("API".into())).await.map_err(map_routing_err)?;
    Ok(StatusCode::NO_CONTENT)
}
