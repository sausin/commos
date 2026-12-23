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
use commos_core::entities::document::{
    Automation, Conference, Document, Organisation, Plugin, Policy, SecretReference,
};
use commos_core::event::{Correlation, Envelope, EventPayload};
use commos_core::events::platform::{
    OrganisationUpdated, PluginDisabled, PluginInstalled, PolicyUpdated, SecretReferenceUpdated,
};

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::calls::ListParams;
use super::problem::Problem;
use crate::control::{automations, rules};
use crate::state::AppState;
use crate::store::{Doc, StoreError, Tx};

/// The routes of one type of document.
pub fn routes<T: Document>() -> Router<AppState> {
    let path = format!("/{}", T::TABLE.replace('_', "-"));
    Router::new()
        .route(&path, get(list::<T>).post(create::<T>))
        .route(&format!("{path}/:id"), get(read::<T>).patch(change::<T>).delete(remove::<T>))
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

pub(super) fn id_of(s: &str) -> Result<Uuid, Problem> {
    Uuid::parse(s).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))
}

/// The fields the platform keeps itself.
const OURS: [&str; 5] = ["id", "tenant_id", "version", "created_at", "updated_at"];

/// Check `fields` against the type, with `base` in place of whatever they say it is.
pub(super) fn build<T: Document>(st: &AppState, base: &EntityBase, mut fields: Map<String, Value>) -> Result<T, Problem> {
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
    match problem::<T>(st, fields) {
        Some(p) => Err(Problem::bad_request(p)),
        None => Ok(made),
    }
}

/// What is wrong with a document that is of the right shape, if anything is.
fn problem<T: Document>(st: &AppState, fields: Value) -> Option<String> {
    let blank = |f: &str| fields.get(f).is_some_and(|v| v.as_str().is_some_and(|s| s.trim().is_empty()));
    if let Some(f) = ["name", "key", "slug"].into_iter().find(|f| T::TABLE != Conference::TABLE && blank(f)) {
        return Some(format!("{f} must not be empty"));
    }
    if fields.get("parent_id").is_some_and(|p| !p.is_null() && *p == fields["id"]) {
        return Some("it cannot be a part of itself".into());
    }
    let shape = |e: serde_json::Error| e.to_string();
    match T::TABLE {
        t if t == Policy::TABLE => serde_json::from_value(fields).map_or_else(|e| Some(shape(e)), |p| rules::problem(&p)),
        t if t == Automation::TABLE => serde_json::from_value(fields)
            .map_or_else(|e| Some(shape(e)), |a| automations::problem(&a, st.automations.mailer.is_some())),
        t if t == SecretReference::TABLE => {
            let r = fields["secret_ref"].as_str().unwrap_or_default();
            let ok = r.starts_with("env://") || r.starts_with("file://");
            (!ok).then(|| "secret_ref says where the secret is: env://NAME or file:///path. Never the secret itself".into())
        }
        _ => None,
    }
}

/// The event that says a document is new or has changed, for those that have one.
fn event_of<T: Document>(d: &T, new: bool) -> Option<Value> {
    fn event<E: EventPayload>(b: &EntityBase, e: E) -> Option<Value> {
        let key = format!("{}:{}:{}", b.id, E::TYPE, b.version);
        Some(Envelope::new(e, &Correlation::root(b.tenant_id), key).to_json())
    }
    let b = d.base();
    let text = |f: &str| {
        let fields = serde_json::to_value(d).unwrap_or_default();
        fields[f].as_str().unwrap_or_default().to_string()
    };
    match T::TABLE {
        t if t == Policy::TABLE => event(b, PolicyUpdated { policy_id: b.id }),
        t if t == Organisation::TABLE && !new => event(b, OrganisationUpdated { organisation_id: b.id }),
        t if t == SecretReference::TABLE => event(b, SecretReferenceUpdated { secret_ref: text("secret_ref") }),
        t if t == Plugin::TABLE && new => {
            event(b, PluginInstalled { plugin_id: b.id, name: text("name"), plugin_version: text("plugin_version") })
        }
        t if t == Plugin::TABLE && text("state") == "DISABLED" => event(b, PluginDisabled { plugin_id: b.id }),
        _ => None,
    }
}

#[derive(Serialize)]
struct Listing {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

pub(super) async fn list<T: Document>(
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
    Json(mut fields): Json<Map<String, Value>>,
) -> Result<impl IntoResponse, Problem> {
    if T::TABLE == Plugin::TABLE {
        fields.remove("state"); // nothing is running just because somebody says so
    }
    let made: T = build(&st, &EntityBase::new(admin.tenant_id), fields)?;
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
    let events = event_of(d, d.base().version == 0).into_iter().collect();
    st.routing.commit(Tx { documents: vec![doc], events, ..Default::default() }).await.map_err(failed)
}

pub(super) async fn read<T: Document>(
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
    merge(&mut fields, Value::Object(changes.into_iter().filter(|(k, _)| !OURS.contains(&k.as_str()) && !(T::TABLE == Plugin::TABLE && k == "state")).collect()));
    let Value::Object(fields) = fields else { return Err(Problem::internal("cannot change an entity")) };
    let changed: T = build(&st, &base, fields)?;
    save(&st, &changed).await?;
    Ok(Json(changed))
}

pub(super) async fn remove<T: Document>(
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
pub(super) fn merge(into: &mut Value, patch: Value) {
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
