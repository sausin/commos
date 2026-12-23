//! The API of entities that are stored as they are ([`Document`]): list, create, read, change and
//! delete, the same for each.
//!
//! Reads are for the tenant and writes for an administrator. A change is a JSON Merge Patch
//! (RFC 7386), and with `If-Match` it applies only to the version named.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::{Map, Value};

use commos_core::common::{EntityBase, Uuid};
use commos_core::entities::document::{Conference, Document, Policy};

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::calls::ListParams;
use super::problem::Problem;
use crate::state::AppState;
use crate::store::{Doc, StoreError, Tx};

/// The routes of one type of document.
pub fn routes<T: Document>() -> Router<AppState> {
    Router::new()
        .route(&format!("/{}", T::TABLE), get(list::<T>).post(create::<T>))
        .route(&format!("/{}/:id", T::TABLE), get(read::<T>).patch(change::<T>).delete(remove::<T>))
}

pub(super) fn failed(e: StoreError) -> Problem {
    match e {
        StoreError::VersionConflict { .. } => {
            Problem::new(StatusCode::CONFLICT, "version_conflict", "somebody else changed it at the same time")
        }
        StoreError::BadCursor => Problem::bad_request(e.to_string()),
        e => Problem::internal(e.to_string()),
    }
}

fn id_of(s: &str) -> Result<Uuid, Problem> {
    Uuid::parse(s).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))
}

/// The fields the platform keeps itself.
const OURS: [&str; 5] = ["id", "tenant_id", "version", "created_at", "updated_at"];

/// Check `fields` against the type, with `base` in place of whatever they say it is.
fn build<T: Document>(base: &EntityBase, mut fields: Map<String, Value>) -> Result<T, Problem> {
    let Ok(Value::Object(own)) = serde_json::to_value(base) else {
        return Err(Problem::internal("cannot write an entity"));
    };
    fields.extend(own);
    let mut fields = Value::Object(fields);
    if T::TABLE == Conference::TABLE {
        fields["participants"] = Value::Array(Vec::new()); // who is there is not for anybody to say
        let pin = fields.get("pin").and_then(Value::as_str);
        if pin.is_some_and(|p| !(4..=12).contains(&p.len()) || !p.bytes().all(|b| b.is_ascii_digit())) {
            return Err(Problem::bad_request("pin must be 4 to 12 digits"));
        }
    }
    let made: T = serde_json::from_value(fields.clone()).map_err(|e| Problem::bad_request(e.to_string()))?;
    if T::TABLE == Policy::TABLE {
        let policy = serde_json::from_value(fields).map_err(|e| Problem::bad_request(e.to_string()))?;
        if let Some(p) = crate::control::rules::problem(&policy) {
            return Err(Problem::bad_request(p));
        }
    }
    Ok(made)
}

#[derive(Serialize)]
struct Listing {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

async fn list<T: Document>(
    State(st): State<AppState>,
    t: TenantContext,
    Query(p): Query<ListParams>,
) -> Result<impl IntoResponse, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 200);
    let page = st.store.list_documents(T::TABLE, t.tenant_id, limit, p.cursor).await.map_err(failed)?;
    Ok(Json(Listing { items: page.items, next_cursor: page.next_cursor }))
}

pub(super) async fn create<T: Document>(
    State(st): State<AppState>,
    admin: AdminContext,
    Json(fields): Json<Map<String, Value>>,
) -> Result<impl IntoResponse, Problem> {
    let made: T = build(&EntityBase::new(admin.tenant_id), fields)?;
    save(&st, &made).await?;
    Ok((StatusCode::CREATED, Json(made)))
}

pub(super) async fn load<T: Document>(st: &AppState, tenant: Uuid, id: &str) -> Result<T, Problem> {
    let found = st.store.get_document(T::TABLE, tenant, id_of(id)?).await.map_err(failed)?;
    let found = found.ok_or_else(|| Problem::not_found(format!("no such {}", T::NAME)))?;
    serde_json::from_value(found).map_err(|e| Problem::internal(e.to_string()))
}

pub(super) async fn save<T: Document>(st: &AppState, d: &T) -> Result<(), Problem> {
    let doc = Doc::of(d).map_err(failed)?;
    st.store.commit(Tx { documents: vec![doc], ..Default::default() }).await.map_err(failed)
}

async fn read<T: Document>(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    Ok(Json(load::<T>(&st, t.tenant_id, &id).await?))
}

pub(super) async fn change<T: Document>(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(changes): Json<Map<String, Value>>,
) -> Result<impl IntoResponse, Problem> {
    let mut now: T = load(&st, admin.tenant_id, &id).await?;
    if let Some(v) = headers.get(header::IF_MATCH).and_then(|v| v.to_str().ok()) {
        if v.trim().trim_matches('"') != now.base().version.to_string() {
            return Err(Problem::new(StatusCode::PRECONDITION_FAILED, "version_mismatch",
                format!("it is at version {} now", now.base().version)));
        }
    }
    now.base_mut().touch();
    let base = now.base().clone();
    let mut fields = serde_json::to_value(&now).map_err(|e| Problem::internal(e.to_string()))?;
    merge(&mut fields, Value::Object(changes.into_iter().filter(|(k, _)| !OURS.contains(&k.as_str())).collect()));
    let Value::Object(fields) = fields else { return Err(Problem::internal("cannot change an entity")) };
    let changed: T = build(&base, fields)?;
    save(&st, &changed).await?;
    Ok(Json(changed))
}

async fn remove<T: Document>(
    State(st): State<AppState>,
    admin: AdminContext,
    Path(id): Path<String>,
) -> Result<StatusCode, Problem> {
    match st.store.delete_document(T::TABLE, admin.tenant_id, id_of(&id)?).await.map_err(failed)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found(format!("no such {}", T::NAME))),
    }
}

/// JSON Merge Patch (RFC 7386 §2).
fn merge(into: &mut Value, patch: Value) {
    let Value::Object(patch) = patch else {
        *into = patch;
        return;
    };
    if !into.is_object() {
        *into = Value::Object(Map::new());
    }
    let Value::Object(into) = into else { return };
    for (k, v) in patch {
        if v.is_null() {
            into.remove(&k);
        } else {
            merge(into.entry(k).or_insert(Value::Null), v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_patch() {
        let mut v = json!({"a": 1, "b": {"c": 2, "d": 3}, "e": [1, 2]});
        merge(&mut v, json!({"a": null, "b": {"c": null, "x": {"y": null, "z": 1}}, "e": [3]}));
        assert_eq!(v, json!({"b": {"d": 3, "x": {"z": 1}}, "e": [3]}));
    }
}
