//! Conference rooms (`/v1/conferences`). What is stored is dealt with like any other document;
//! who is in a room, and what can be done with them, is live.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use commos_core::common::Uuid;
use commos_core::entities::call::Direction;
use commos_core::entities::document::{Conference, ConferenceState, Document};
use serde::Deserialize;
use serde_json::{json, Value};

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::calls::{map_routing_err, ListParams};
use super::documents::{change, create, failed, load, save};
use super::problem::Problem;
use crate::control::dest::Dest;
use crate::control::routing::OriginateRequest;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/conferences", get(list).post(create::<Conference>))
        .route("/conferences/:id", get(read).patch(change::<Conference>).delete(end))
        .route("/conferences/:id/participants", get(participants))
        .route("/conferences/:id/invite", post(invite))
        .route("/conferences/:id/mute", post(mute))
}

/// Who is there, as addresses.
fn present(st: &AppState, id: Uuid) -> Vec<String> {
    let show = |g: crate::sip::conference::Guest| format!("{}:{}", if g.internal { "sip" } else { "tel" }, g.number);
    st.routing.rooms.present(id).into_iter().map(|p| show(p.guest)).collect()
}

async fn list(State(st): State<AppState>, t: TenantContext, Query(p): Query<ListParams>) -> Result<Json<Value>, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 200);
    let mut page = st.store.list_documents(Conference::TABLE, t.tenant_id, limit, p.cursor).await.map_err(failed)?;
    for c in &mut page.items {
        if let Some(id) = c["id"].as_str().and_then(|i| Uuid::parse(i).ok()) {
            c["participants"] = json!(present(&st, id));
        }
    }
    Ok(Json(json!({ "items": page.items, "next_cursor": page.next_cursor })))
}

async fn read(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<Conference>, Problem> {
    let mut c: Conference = load(&st, t.tenant_id, &id).await?;
    c.participants = present(&st, c.base.id);
    Ok(Json(c))
}

/// `DELETE`: nobody can join any more, and whoever is there is hung up on.
async fn end(State(st): State<AppState>, admin: AdminContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let mut c: Conference = load(&st, admin.tenant_id, &id).await?;
    if c.state != ConferenceState::Ended {
        c.state = ConferenceState::Ended;
        c.base.touch();
        save(&st, &c).await?;
    }
    st.routing.rooms.close(c.base.id);
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/conferences/{id}/participants`: who is there, whether they are muted or speaking, and the
/// call by which each can be hung up on.
async fn participants(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<Value>, Problem> {
    let c: Conference = load(&st, t.tenant_id, &id).await?;
    Ok(Json(json!({ "items": st.routing.rooms.present(c.base.id), "next_cursor": null })))
}

#[derive(Deserialize)]
struct Invite {
    /// Whom to call: `sip:201`, or `external:+14155550100`.
    to_ref: String,
}

/// `POST /v1/conferences/{id}:invite`: call somebody, and put them in when they answer.
async fn invite(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
    Json(body): Json<Invite>,
) -> Result<(StatusCode, Json<Conference>), Problem> {
    let mut c: Conference = load(&st, t.tenant_id, &id).await?;
    if c.state == ConferenceState::Ended {
        return Err(Problem::new(StatusCode::CONFLICT, "conference_ended", "the conference has ended"));
    }
    let direction = match Dest::parse(&body.to_ref) {
        Dest::External(_) => Direction::Outbound,
        Dest::Extension(_) => Direction::Internal,
        _ => return Err(Problem::bad_request("to_ref must be an extension or an outside number")),
    };
    let to_ref = format!("conference:{}", c.base.id);
    let req = OriginateRequest { direction, from_ref: body.to_ref, to_ref, idempotency_key: None };
    st.routing.originate(t.tenant_id, req).await.map_err(map_routing_err)?;
    c.participants = present(&st, c.base.id);
    Ok((StatusCode::ACCEPTED, Json(c)))
}

#[derive(Deserialize)]
struct Mute {
    call_id: Uuid,
    muted: bool,
}

/// `POST /v1/conferences/{id}/mute`
async fn mute(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
    Json(body): Json<Mute>,
) -> Result<StatusCode, Problem> {
    let c: Conference = load(&st, t.tenant_id, &id).await?;
    match st.routing.rooms.mute(c.base.id, body.call_id, body.muted) {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found("they are not in this conference")),
    }
}
