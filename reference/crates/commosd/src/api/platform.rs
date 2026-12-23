//! The parts of the platform around the calls: the organisation, what users may do and how they
//! prove who they are, the activity log, work for outside programs, plugins, secrets and exports.

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use commos_core::common::{Currency, EntityBase, Timestamp, Uuid};
use commos_core::entities::device::Device;
use commos_core::entities::document::{
    AIJob, AIJobStatus, AuditEntry, AuthMethod, Document, Identity, Organisation, Plugin, PluginState, SecretReference,
};
use commos_core::entities::object::ObjectKind;
use commos_core::entities::user::User;
use commos_core::events::platform::{
    CapabilityGranted, CapabilityRevoked, ExportReady, PluginUninstalled, ProvisioningFinished, ProvisioningStarted,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::net::SocketAddr;
use std::time::Duration;

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::directory::prob;
use super::documents::{self, failed, id_of, load, save};
use super::problem::Problem;
use crate::config::SecretRef;
use crate::control::identities::{Claim, IdentityError};
use crate::control::{ai_jobs, audit, exports};
use crate::sip::reboot::RebootResult;
use crate::state::AppState;

/// How long proof of who somebody is lasts, given over the API: a working day.
const SESSION: Duration = Duration::from_secs(8 * 3600);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/organisations", get(organisations).post(add_organisation))
        .route("/organisations/:id", get(organisation).patch(change_organisation).delete(remove_organisation))
        .route("/users/:id/grant", post(grant))
        .route("/users/:id/revoke", post(revoke))
        .route("/users/:id/pin", get(has_pin).put(set_pin).delete(clear_pin))
        .route("/identities/authenticate", post(authenticate))
        .route("/audit", get(documents::list::<AuditEntry>))
        .route("/audit/check", get(check_audit))
        .route("/audit/:id", get(documents::read::<AuditEntry>))
        .route("/ai/jobs", get(documents::list::<AIJob>).post(queue_job))
        .route("/ai/jobs/:id", get(documents::read::<AIJob>).patch(advance_job))
        .route("/ai/jobs/:id/cancel", post(cancel_job))
        .route("/plugins", get(documents::list::<Plugin>).post(documents::create::<Plugin>))
        .route(
            "/plugins/:id",
            get(documents::read::<Plugin>).patch(documents::change::<Plugin>).delete(uninstall),
        )
        .route("/plugins/:id/enable", post(enable))
        .route("/plugins/:id/disable", post(disable))
        .route("/secrets", get(secrets).post(documents::create::<SecretReference>))
        .route("/secrets/:id", axum::routing::delete(documents::remove::<SecretReference>))
        .route("/billing/exports", post(export))
        .route("/devices/:id/provision", post(provision))
}

// --- the organisation ----------------------------------------------------------------------------

/// The tenant's own, made the first time anybody looks. Its id is the tenant's, which is what call
/// records name.
async fn own(st: &AppState, tenant: Uuid) -> Result<Organisation, Problem> {
    match load::<Organisation>(st, tenant, &tenant.to_string()).await {
        Err(p) if p.status == StatusCode::NOT_FOUND.as_u16() => {}
        r => return r,
    }
    let new = Organisation {
        base: EntityBase { id: tenant, ..EntityBase::new(tenant) },
        name: "My organisation".into(),
        slug: "my-organisation".into(),
        default_currency: Currency::parse("USD").expect("a currency"),
        region: None,
        settings: None,
    };
    save(st, &new).await?;
    Ok(new)
}

/// The tenant's own; for whoever runs this box, everybody's who shares it.
async fn organisations(State(st): State<AppState>, t: TenantContext, a: Option<AdminContext>) -> Result<Json<Value>, Problem> {
    let own = own(&st, t.tenant_id).await?;
    let items = match a.is_some_and(|a| a.owns_the_box().is_ok()) {
        true => st.store.organisations().await.map_err(failed)?,
        false => vec![own],
    };
    Ok(Json(json!({ "items": items, "next_cursor": null })))
}

/// Let another organisation use this box, with extensions, lines and everything else of its own.
async fn add_organisation(
    State(st): State<AppState>,
    a: AdminContext,
    Json(fields): Json<Map<String, Value>>,
) -> Result<impl IntoResponse, Problem> {
    a.owns_the_box()?;
    own(&st, a.tenant_id).await?;
    let id = Uuid::now_v7();
    let base = EntityBase { id, ..EntityBase::new(id) };
    let mut fields = fields;
    fields.entry("default_currency").or_insert(json!(own(&st, a.tenant_id).await?.default_currency));
    let new: Organisation = documents::build(&st, &base, fields)?;
    apart(&st, &new).await?;
    save(&st, &new).await?;
    Ok((StatusCode::CREATED, Json(new)))
}

/// Phones say who they belong to by name, so no two may have the same one.
async fn apart(st: &AppState, new: &Organisation) -> Result<(), Problem> {
    let domain = crate::sip::server::domain_of(new);
    let odd = |d: &String| !d.contains('.') || !d.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') || d.parse::<std::net::IpAddr>().is_ok();
    if domain.as_ref().is_some_and(odd) {
        return Err(Problem::bad_request("sip_domain must be a name such as acme.example.com"));
    }
    // Without a domain, the short name is part of one.
    if new.slug.is_empty() || !new.slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        return Err(Problem::bad_request("slug must be lower-case letters, digits and hyphens"));
    }
    for o in st.store.organisations().await.map_err(failed)?.iter().filter(|o| o.base.id != new.base.id) {
        if o.slug == new.slug || (domain.is_some() && crate::sip::server::domain_of(o) == domain) {
            let why = format!("{} already goes by that name", o.name);
            return Err(Problem::new(StatusCode::CONFLICT, "conflict", why));
        }
    }
    Ok(())
}

async fn remove_organisation(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    a.owns_the_box()?;
    let id = id_of(&id)?;
    if id.to_string() == super::admin::ADMIN_DEV_TENANT {
        return Err(Problem::bad_request("this box cannot do without its own organisation"));
    }
    if !st.store.list_extensions(id, 1, None).await.map_err(failed)?.items.is_empty() {
        let why = "it still has extensions; delete those first";
        return Err(Problem::new(StatusCode::CONFLICT, "conflict", why));
    }
    match st.store.delete_document(Organisation::TABLE, id, id).await.map_err(failed)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found("no such organisation")),
    }
}

async fn organisation(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<Organisation>, Problem> {
    let own = own(&st, t.tenant_id).await?;
    match id_of(&id)? == own.base.id {
        true => Ok(Json(own)),
        false => Err(Problem::not_found("no such organisation")),
    }
}

async fn change_organisation(
    state: State<AppState>,
    mut admin: AdminContext,
    id: Path<String>,
    headers: axum::http::HeaderMap,
    changes: Json<Map<String, Value>>,
) -> Result<impl IntoResponse, Problem> {
    let mut now = own(&state, admin.tenant_id).await?;
    if admin.owns_the_box().is_ok() {
        admin.tenant_id = id_of(&id)?;
        now = load(&state, admin.tenant_id, &id).await?;
    }
    let mut then = serde_json::to_value(&now).map_err(|e| Problem::internal(e.to_string()))?;
    for (k, v) in changes.iter() {
        then[k] = v.clone();
    }
    // Whatever else is wrong with it is said below.
    if let Ok(then) = serde_json::from_value(then) {
        apart(&state, &then).await?;
    }
    documents::change::<Organisation>(state, admin, id, headers, changes).await
}

// --- what users may do ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Which {
    capability: String,
}

async fn allow(st: AppState, tenant: Uuid, id: &str, capability: String, yes: bool) -> Result<Json<User>, Problem> {
    let user_id = id_of(id)?;
    let (user, changed) = st.provisioning.allow(tenant, user_id, &capability, yes).await.map_err(prob)?;
    if changed {
        let noted = match yes {
            true => st.routing.note(tenant, CapabilityGranted { user_id, capability }).await,
            false => st.routing.note(tenant, CapabilityRevoked { user_id, capability }).await,
        };
        noted.map_err(failed)?;
    }
    Ok(Json(user))
}

async fn grant(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>, Json(w): Json<Which>) -> Result<Json<User>, Problem> {
    allow(st, a.tenant_id, &id, w.capability, true).await
}

async fn revoke(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>, Json(w): Json<Which>) -> Result<Json<User>, Problem> {
    allow(st, a.tenant_id, &id, w.capability, false).await
}

// --- who they are --------------------------------------------------------------------------------

fn who_problem(e: IdentityError) -> Problem {
    let detail = e.to_string();
    match e {
        IdentityError::Wrong => Problem::unauthorized(detail),
        IdentityError::Wait(_) => Problem::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", detail),
        IdentityError::Taken => Problem::new(StatusCode::CONFLICT, "conflict", detail),
        IdentityError::Unsupported | IdentityError::BadPin => Problem::bad_request(detail),
        IdentityError::NoSuchUser => Problem::not_found(detail),
        IdentityError::Store(e) => failed(e),
    }
}

#[derive(Deserialize)]
struct Pin {
    pin: String,
}

async fn has_pin(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<Json<Value>, Problem> {
    let set = st.identities.has_pin(a.tenant_id, id_of(&id)?).await.map_err(failed)?;
    Ok(Json(json!({ "set": set })))
}

async fn set_pin(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>, Json(p): Json<Pin>) -> Result<StatusCode, Problem> {
    st.identities.set_pin(a.tenant_id, id_of(&id)?, Some(&p.pin)).await.map_err(who_problem)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_pin(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    st.identities.set_pin(a.tenant_id, id_of(&id)?, None).await.map_err(who_problem)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Proof {
    user_id: Option<Uuid>,
    device_id: Option<Uuid>,
    method: AuthMethod,
    #[serde(default)]
    credential: String,
}

async fn authenticate(
    State(st): State<AppState>,
    t: TenantContext,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Json(p): Json<Proof>,
) -> Result<(StatusCode, Json<Identity>), Problem> {
    let claim = Claim {
        method: p.method,
        user: p.user_id,
        device: p.device_id,
        pin: p.credential,
        from: from.ip().to_string(),
        lasting: SESSION,
    };
    let identity = st.identities.authenticate(t.tenant_id, claim).await.map_err(who_problem)?;
    Ok((StatusCode::CREATED, Json(identity)))
}

// --- the activity log ----------------------------------------------------------------------------

async fn check_audit(State(st): State<AppState>, t: TenantContext) -> Result<Json<audit::Checked>, Problem> {
    st.audit.check(t.tenant_id).await.map(Json).map_err(failed)
}

// --- work for outside programs -------------------------------------------------------------------

#[derive(Deserialize)]
struct NewJob {
    kind: String,
    consumer_key: Option<String>,
    #[serde(default)]
    input_refs: Vec<String>,
}

async fn queue_job(State(st): State<AppState>, t: TenantContext, Json(j): Json<NewJob>) -> Result<(StatusCode, Json<AIJob>), Problem> {
    if j.kind.trim().is_empty() {
        return Err(Problem::bad_request("kind is required"));
    }
    let job = ai_jobs::queue(&st.routing, t.tenant_id, j.kind, j.consumer_key, j.input_refs).await.map_err(failed)?;
    Ok((StatusCode::CREATED, Json(job)))
}

#[derive(Deserialize)]
struct Advance {
    status: AIJobStatus,
    result_object_id: Option<Uuid>,
    error: Option<String>,
}

async fn advance(st: &AppState, tenant: Uuid, id: &str, to: Advance) -> Result<Json<AIJob>, Problem> {
    let job: AIJob = load(st, tenant, id).await?;
    if let Some(o) = to.result_object_id {
        let known = st.store.get_object(tenant, o).await.map_err(failed)?;
        known.ok_or_else(|| Problem::bad_request("result_object_id names no object"))?;
    }
    let was = job.status;
    let moved = ai_jobs::advance(&st.routing, job, to.status, to.result_object_id, to.error).await.map_err(failed)?;
    moved.map(Json).ok_or_else(|| {
        Problem::new(StatusCode::CONFLICT, "illegal_state", format!("a job that is {was} cannot become {}", to.status))
    })
}

/// How whoever took a job on says that they have started, finished or failed.
async fn advance_job(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>, Json(to): Json<Advance>) -> Result<Json<AIJob>, Problem> {
    advance(&st, t.tenant_id, &id, to).await
}

async fn cancel_job(State(st): State<AppState>, t: TenantContext, Path(id): Path<String>) -> Result<Json<AIJob>, Problem> {
    let to = Advance { status: AIJobStatus::Failed, result_object_id: None, error: Some("cancelled".into()) };
    advance(&st, t.tenant_id, &id, to).await
}

// --- plugins -------------------------------------------------------------------------------------

/// There is nothing in this server to run plugins with, so none can be enabled: one that is
/// enabled but does nothing would be worse.
async fn enable(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<Json<Plugin>, Problem> {
    load::<Plugin>(&st, a.tenant_id, &id).await?;
    Err(Problem::new(StatusCode::NOT_IMPLEMENTED, "no_plugin_runtime", "this server can keep a record of plugins but cannot run them; use webhooks or automations"))
}

async fn set_state(st: &AppState, tenant: Uuid, id: &str, to: PluginState) -> Result<Plugin, Problem> {
    let mut p: Plugin = load(st, tenant, id).await?;
    if p.state != to {
        p.state = to;
        p.base.touch();
        save(st, &p).await?;
    }
    Ok(p)
}

async fn disable(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<Json<Plugin>, Problem> {
    set_state(&st, a.tenant_id, &id, PluginState::Disabled).await.map(Json)
}

async fn uninstall(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    let p = set_state(&st, a.tenant_id, &id, PluginState::Uninstalled).await?;
    st.routing.note(a.tenant_id, PluginUninstalled { plugin_id: p.base.id }).await.map_err(failed)?;
    Ok(StatusCode::NO_CONTENT)
}

// --- secrets -------------------------------------------------------------------------------------

#[derive(Serialize)]
struct Secret {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    name: String,
    secret_ref: String,
    /// Whether there is something there to read.
    available: bool,
}

/// Every place a secret is kept, whether it is named in `pbx.yaml`, used by a webhook or
/// registered here. Never the secret.
async fn secrets(State(st): State<AppState>, a: AdminContext) -> Result<Json<Value>, Problem> {
    let mut all: Vec<(Option<Uuid>, String, String)> = Vec::new();
    all.extend(st.secret_refs.iter().map(|(name, r)| (None, name.clone(), r.clone())));
    let hooks = st.store.list_webhooks(a.tenant_id, 200, None).await.map_err(failed)?;
    all.extend(hooks.items.into_iter().filter_map(|w| Some((None, format!("webhook {}", w.url), w.secret_ref?))));
    let own = crate::store::all_documents::<SecretReference>(&*st.store, a.tenant_id).await.map_err(failed)?;
    all.extend(own.into_iter().map(|s| (Some(s.base.id), s.name, s.secret_ref)));
    let items: Vec<Secret> = all
        .into_iter()
        .map(|(id, name, secret_ref)| {
            let available = SecretRef { ref_uri: secret_ref.clone() }.resolve().is_ok();
            Secret { id, name, secret_ref, available }
        })
        .collect();
    Ok(Json(json!({ "items": items, "next_cursor": null })))
}

// --- exports -------------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct Range {
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    /// Only calls of this extension.
    extension: Option<String>,
}

/// Every call in a period as a spreadsheet (CSV), kept as an object.
async fn export(State(st): State<AppState>, t: TenantContext, body: Option<Json<Range>>) -> Result<(StatusCode, Json<Value>), Problem> {
    let r = body.map(|Json(r)| r).unwrap_or_default();
    let csv = exports::calls(&*st.store, t.tenant_id, r.from, r.to, r.extension.as_deref()).await.map_err(failed)?;
    let kept = st.objects.put(t.tenant_id, ObjectKind::Export, Some("text/csv".into()), csv.as_bytes()).await;
    let object = kept.map_err(|e| Problem::internal(e.to_string()))?;
    let ready = ExportReady { export_id: Uuid::now_v7(), object_id: object.base.id };
    st.routing.note(t.tenant_id, ready.clone()).await.map_err(failed)?;
    Ok((StatusCode::ACCEPTED, Json(json!(ready))))
}

// --- phones --------------------------------------------------------------------------------------

/// Have a phone fetch its settings again, by restarting it.
async fn provision(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<Json<Device>, Problem> {
    let device_id = id_of(&id)?;
    let device = st.store.get_device(a.tenant_id, device_id).await.map_err(failed)?;
    let device = device.ok_or_else(|| Problem::not_found("no such device"))?;
    let number = st.phones.number_of(a.tenant_id, device_id).await;
    let number = number.ok_or_else(|| Problem::new(StatusCode::CONFLICT, "illegal_state", "no extension is on this phone"))?;
    st.routing.note(a.tenant_id, ProvisioningStarted { device_id }).await.map_err(failed)?;
    let r = crate::sip::reboot::reboot_registered(&st.registrations, &st.store, st.media_ip, a.tenant_id, &number).await;
    let result = match &r {
        RebootResult::Sent { .. } => "restarting".to_string(),
        RebootResult::NotRegistered => "it is not on line".into(),
        RebootResult::Challenged => "it wants a password we do not have".into(),
        RebootResult::Unreachable(e) => format!("cannot reach it: {e}"),
    };
    let finished = ProvisioningFinished { device_id, result: result.clone() };
    st.routing.note(a.tenant_id, finished).await.map_err(failed)?;
    match r {
        RebootResult::Sent { .. } => Ok(Json(device)),
        _ => Err(Problem::new(StatusCode::CONFLICT, "phone_unreachable", result)),
    }
}
