//! `/v1/queues` — the contact-centre Queue resource (`list_queues` / `create_queue` /
//! `get_queue`).
//!
//! Faithful to the frozen API: cursor pagination returning `{items, next_cursor}`,
//! Problem-details errors, and strict tenant scoping. The contact-centre peer of
//! `/v1/channels` and `/v1/calls`.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use commos_core::common::Uuid;
use commos_core::entities::queue::Queue;

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::problem::Problem;
use crate::control::agents::{Assignment, EnqueueError};
use crate::control::queue::QueueInput;
use crate::state::AppState;

/// Query params for `list_queues` (OpenAPI `Limit` default 50 / max 200, `Cursor`).
#[derive(Deserialize)]
pub struct ListParams {
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Serialize)]
pub struct QueuePage {
    pub items: Vec<Queue>,
    pub next_cursor: Option<String>,
}

/// `GET /v1/queues`
pub async fn list_queues(
    State(st): State<AppState>,
    tenant: TenantContext,
    Query(params): Query<ListParams>,
) -> Result<Json<QueuePage>, Problem> {
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let page = st
        .store
        .list_queues(tenant.tenant_id, limit, params.cursor)
        .await
        .map_err(|e| Problem::internal(e.to_string()))?;
    Ok(Json(QueuePage {
        items: page.items,
        next_cursor: page.next_cursor,
    }))
}

/// Bound the member set so a single request cannot store an unbounded blob.
fn check(q: &QueueInput) -> Result<(), Problem> {
    if q.members.len() > 1024 {
        return Err(Problem::bad_request("members must be at most 1024 entries"));
    }
    if q.members.iter().chain(&q.overflow_ref).chain(&q.label).any(|m| m.len() > 512) {
        return Err(Problem::bad_request("each member, overflow_ref and label must be at most 512 characters"));
    }
    Ok(())
}

/// `POST /v1/queues` — create a Queue.
pub async fn create_queue(
    State(st): State<AppState>,
    tenant: TenantContext,
    Json(body): Json<QueueInput>,
) -> Result<impl IntoResponse, Problem> {
    check(&body)?;
    let queue = st
        .queues
        .create_queue(tenant.tenant_id, body)
        .await
        .map_err(|e| Problem::internal(e.to_string()))?;

    Ok((StatusCode::CREATED, Json(queue)))
}

/// `PATCH /v1/queues/{id}` — full replace of the mutable fields.
pub async fn patch_queue(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
    Json(body): Json<QueueInput>,
) -> Result<Json<Queue>, Problem> {
    check(&body)?;
    let id = Uuid::parse(&id).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))?;
    match st.queues.update_queue(admin.tenant_id, id, body).await {
        Ok(Some(q)) => Ok(Json(q)),
        Ok(None) => Err(Problem::not_found("no such queue")),
        Err(e) => Err(Problem::internal(e.to_string())),
    }
}

/// `DELETE /v1/queues/{id}`
pub async fn delete_queue(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    let id = Uuid::parse(&id).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))?;
    match st.queues.delete_queue(admin.tenant_id, id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(Problem::not_found("no such queue")),
        Err(e) => Err(Problem::internal(e.to_string())),
    }
}

/// `GET /v1/queues/{id}`
pub async fn get_queue(
    State(st): State<AppState>,
    tenant: TenantContext,
    Path(id): Path<String>,
) -> Result<Json<Queue>, Problem> {
    let id = Uuid::parse(&id).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))?;
    match st
        .store
        .get_queue(tenant.tenant_id, id)
        .await
        .map_err(|e| Problem::internal(e.to_string()))?
    {
        Some(queue) => Ok(Json(queue)),
        None => Err(Problem::not_found("no such queue")),
    }
}

/// Body for `enqueue_call`: the Call to distribute onto this Queue.
#[derive(Deserialize)]
pub struct EnqueueCall {
    pub call_id: String,
}

/// `POST /v1/queues/{id}/enqueue` — enqueue a Call and distribute it to an available agent
/// (basic ACD). Returns the [`Assignment`] naming the agent that took the call.
///
/// Maps [`EnqueueError`] → `404` (no such queue) / `409` (no available agent).
pub async fn enqueue_call(
    State(st): State<AppState>,
    tenant: TenantContext,
    Path(queue_id): Path<String>,
    Json(body): Json<EnqueueCall>,
) -> Result<Json<Assignment>, Problem> {
    let queue_id =
        Uuid::parse(&queue_id).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))?;
    let call_id = Uuid::parse(&body.call_id)
        .map_err(|_| Problem::bad_request("call_id is not a valid UUIDv7"))?;

    let assignment = st
        .agents
        .enqueue(tenant.tenant_id, queue_id, call_id)
        .await
        .map_err(|e| match e {
            EnqueueError::QueueNotFound => Problem::not_found("no such queue"),
            EnqueueError::NoAgentAvailable => Problem::new(
                StatusCode::CONFLICT,
                "no_agent_available",
                "no available agent to take the call",
            ),
            EnqueueError::Store(inner) => Problem::internal(inner.to_string()),
        })?;

    Ok(Json(assignment))
}
