//! `/v1/call-flows` — versioned routing programs (Volume 4; capability `routing.manage`).
//!
//! Reads (list/get/revisions) are tenant-scoped; writes (create/edit/publish/rollback) are
//! admin-gated, mirroring the provisioning directory. Publishing snapshots the draft graph
//! into immutable, append-only revision history and emits `CallFlowPublished`; rollback
//! republishes a prior revision as a new one (`/publish` and `/rollback` are the action
//! sub-paths — same command, same event — since axum can't bind `{id}:publish` in one
//! segment).

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};

use commos_core::common::Uuid;
use commos_core::entities::call_flow::{CallFlow, CallFlowRevision};

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::calls::ListParams;
use super::problem::Problem;
use crate::control::callflow::CallFlowError;
use crate::state::AppState;

fn cid(s: &str) -> Result<Uuid, Problem> {
    Uuid::parse(s).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))
}

/// Map a call-flow-service error onto the right Problem status.
fn cferr(e: CallFlowError) -> Problem {
    match e {
        CallFlowError::NotFound => Problem::not_found("no such call flow"),
        CallFlowError::RevisionNotFound => Problem::not_found("no such published revision"),
        CallFlowError::Store(crate::store::StoreError::VersionConflict { .. }) => {
            Problem::new(StatusCode::CONFLICT, "version_conflict", "concurrent modification")
        }
        CallFlowError::Store(e) => Problem::internal(e.to_string()),
    }
}

#[derive(Serialize)]
pub struct CallFlowPage {
    pub items: Vec<CallFlow>,
    pub next_cursor: Option<String>,
}

/// `GET /v1/call-flows`
pub async fn list_call_flows(
    State(st): State<AppState>,
    t: TenantContext,
    Query(p): Query<ListParams>,
) -> Result<Json<CallFlowPage>, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 200);
    let page = st.call_flows.list(t.tenant_id, limit, p.cursor).await.map_err(cferr)?;
    Ok(Json(CallFlowPage { items: page.items, next_cursor: page.next_cursor }))
}

/// Body for `create_call_flow`. Server-managed fields (id, version, state, timestamps) are
/// assigned by the platform; a client supplies only `name` and an optional initial `graph`.
#[derive(Deserialize)]
pub struct CreateCallFlow {
    pub name: String,
    #[serde(default)]
    pub graph: Option<serde_json::Value>,
}

/// `POST /v1/call-flows` — create a DRAFT call flow (admin).
pub async fn create_call_flow(
    State(st): State<AppState>,
    admin: AdminContext,
    Json(body): Json<CreateCallFlow>,
) -> Result<impl IntoResponse, Problem> {
    let cf = st.call_flows.create(admin.tenant_id, body.name, body.graph).await.map_err(cferr)?;
    Ok((StatusCode::CREATED, Json(cf)))
}

/// Whether a flow that starts with opening hours is open.
#[derive(Serialize)]
pub struct CallFlowStatus {
    pub call_flow_id: Uuid,
    pub open: bool,
}

/// `GET /v1/call-flow-status`: which opening hours are open right now.
pub async fn call_flow_status(State(st): State<AppState>, t: TenantContext) -> Json<serde_json::Value> {
    use crate::control::flow::{default_zone, Node};
    let table = st.dial_tables.of(t.tenant_id).get().await;
    let zone = default_zone(st.timezone.as_deref());
    let now = jiff::Timestamp::now();
    let items: Vec<_> = table
        .flows
        .iter()
        .filter_map(|(id, flow)| match flow.nodes.get(&flow.entry)? {
            Node::Hours { hours, .. } => Some(CallFlowStatus { call_flow_id: *id, open: hours.is_open(now, &zone) }),
            _ => None,
        })
        .collect();
    Json(serde_json::json!({ "items": items, "next_cursor": null }))
}

/// `DELETE /v1/call-flows/{id}` (admin).
pub async fn delete_call_flow(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    st.call_flows.delete(admin.tenant_id, cid(&id)?).await.map_err(cferr)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /v1/call-flows/{id}`
pub async fn get_call_flow(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
) -> Result<Json<CallFlow>, Problem> {
    let cf = st.call_flows.get(t.tenant_id, cid(&id)?).await.map_err(cferr)?;
    Ok(Json(cf))
}

/// Body for `patch_call_flow` — edit the draft `name` and/or `graph` (admin).
#[derive(Deserialize)]
pub struct PatchCallFlow {
    pub name: Option<String>,
    pub graph: Option<serde_json::Value>,
}

/// `PATCH /v1/call-flows/{id}` — edit the draft (returns the flow to DRAFT).
pub async fn patch_call_flow(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
    Json(body): Json<PatchCallFlow>,
) -> Result<Json<CallFlow>, Problem> {
    let cf = st
        .call_flows
        .edit(admin.tenant_id, cid(&id)?, body.name, body.graph)
        .await
        .map_err(cferr)?;
    Ok(Json(cf))
}

/// `POST /v1/call-flows/{id}/publish` — publish the current draft (admin), emitting
/// `CallFlowPublished`.
pub async fn publish_call_flow(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
) -> Result<Json<CallFlow>, Problem> {
    let draft = st.call_flows.get(admin.tenant_id, cid(&id)?).await.map_err(cferr)?;
    // An empty flow may be published (it does nothing); one with mistakes may not.
    if draft.graph["nodes"].as_array().is_some_and(|n| !n.is_empty()) {
        if let Err(problems) = crate::control::flow::Flow::parse(&draft.graph) {
            return Err(Problem::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_call_flow", problems.join("; ")));
        }
    }
    let cf = st.call_flows.publish(admin.tenant_id, cid(&id)?).await.map_err(cferr)?;
    Ok(Json(cf))
}

/// Body for `rollback_call_flow`: the prior published version to republish.
#[derive(Deserialize)]
pub struct RollbackCallFlow {
    pub target_version: u64,
}

/// `POST /v1/call-flows/{id}/rollback` — republish a prior revision as a new PUBLISHED
/// version (admin). Append-only: the target revision is never mutated.
pub async fn rollback_call_flow(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
    Json(body): Json<RollbackCallFlow>,
) -> Result<Json<CallFlow>, Problem> {
    let cf = st
        .call_flows
        .rollback(admin.tenant_id, cid(&id)?, body.target_version)
        .await
        .map_err(cferr)?;
    Ok(Json(cf))
}

#[derive(Serialize)]
pub struct RevisionsPage {
    pub items: Vec<CallFlowRevision>,
}

/// `GET /v1/call-flows/{id}/revisions` — the append-only publish history (ascending by
/// version). Operational read outside the frozen surface, alongside publish/rollback.
pub async fn list_call_flow_revisions(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
) -> Result<Json<RevisionsPage>, Problem> {
    let items = st.call_flows.revisions(t.tenant_id, cid(&id)?).await.map_err(cferr)?;
    Ok(Json(RevisionsPage { items }))
}
