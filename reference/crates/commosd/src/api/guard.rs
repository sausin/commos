//! Around every change made through the API: is whoever makes it allowed to, and a record of it.
//!
//! A token that names a user can do what that user's capabilities say (Volume 9 §4), including what
//! otherwise takes an administrator. A token that names nobody is a service's, and is not checked
//! further.

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, FromRequestParts, MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use commos_core::common::Uuid;
use commos_core::entities::user::UserState;
use serde_json::Value;
use std::net::SocketAddr;

use super::admin::{AdminContext, ADMIN_DEV_TENANT};
use super::auth::TenantContext;
use super::problem::Problem;
use crate::control::audit::Deed;
use crate::state::AppState;

/// In a request's extensions: a user who may do this without being an administrator.
#[derive(Clone, Copy)]
pub struct Granted(pub Uuid);

/// The capability it takes, given the parts of the path that are not ids.
fn capability(method: &Method, path: &[&str]) -> Option<&'static str> {
    let changes = method != Method::GET;
    Some(match (path.first().copied()?, path.last().copied()?) {
        (_, "grant" | "revoke") | ("capabilities", _) if changes => "iam.manage",
        ("organisations" | "departments" | "onboarding" | "config", _) if changes => "org.manage",
        ("users", _) if changes => "users.manage",
        ("policies", _) if changes => "policy.manage",
        ("devices" | "registrations", _) if changes => "provision.devices",
        ("extensions", "check-in" | "check-out") => "desks.manage",
        ("extensions" | "dids", _) if changes => "numbering.manage",
        ("extensions", "sip-credential") => "numbering.manage",
        ("carriers" | "gateways" | "trunks", _) if changes => "carriers.manage",
        ("routes" | "call-flows" | "ivrs" | "queues" | "ring-groups" | "forwardings", _) if changes => "routing.manage",
        ("calls", "calls") if *method == Method::POST => "calls.originate",
        ("calls", _) if changes => "calls.control",
        ("conferences", _) if changes => "conf.manage",
        ("channels" | "threads", _) if changes => "messaging.manage",
        ("messages", _) if changes => "messaging.send",
        ("video-rooms", _) if changes => "video.manage",
        ("agents", _) if changes => "cc.manage",
        ("cost-centres", _) if changes => "billing.manage",
        ("webhooks" | "automations", _) if changes => "integrations.manage",
        ("plugins", _) if changes => "plugins.manage",
        ("objects", _) => "objects.rw",
        ("recordings", _) => "recordings.view",
        ("cdrs", _) => "billing.view",
        ("billing", _) => "billing.export",
        ("ai", _) => "ai.jobs",
        ("audit", _) => "audit.view",
        ("secrets", _) => "secrets.manage",
        ("certificates", _) => "certs.manage",
        // The box's own affairs, which no organisation on it can be given a say in.
        ("backups" | "blocked-addresses" | "settings" | "system", _) => "system.manage",
        _ => return None,
    })
}

/// Whether somebody with these capabilities may do what takes `needs`.
pub(super) fn allows(has: &[String], needs: &str) -> bool {
    // Who may change extensions may check people in and out of them.
    has.iter().any(|c| c == needs || (needs == "desks.manage" && c == "numbering.manage"))
}

/// Things that happen all the time, or have a record of their own.
fn is_routine(path: &[&str]) -> bool {
    // Changes nothing.
    path == ["settings", "check"] || matches!(
        path.first(),
        Some(&("messages" | "presence" | "agents" | "registrations" | "channels" | "threads" | "voicemails" | "identities"))
    )
}

fn action(method: &Method, path: &[&str], one: bool) -> String {
    let (what, verb) = match path {
        // `/extensions/:id/check-out`
        [what, .., verb] if one => (what.to_string(), verb.to_string()),
        _ => {
            let verb = match *method {
                Method::DELETE => "delete",
                Method::PATCH => "change",
                Method::PUT => "replace",
                _ => "create",
            };
            (path.join("."), verb.to_string())
        }
    };
    format!("{what}.{verb}")
}

/// The answer, and what it says if it is a small piece of JSON.
async fn look_at(resp: Response) -> (Response, Value) {
    use axum::body::HttpBody;
    let json = resp.headers().get("content-type").is_some_and(|t| t.as_bytes().ends_with(b"json"));
    let small = resp.body().size_hint().exact().is_some_and(|n| n < 64 * 1024);
    if !json || !small {
        return (resp, Value::Null);
    }
    let (parts, body) = resp.into_parts();
    let bytes = to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let said = serde_json::from_slice(&bytes).unwrap_or_default();
    (Response::from_parts(parts, Body::from(bytes)), said)
}

pub async fn guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let pattern = req.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string()).unwrap_or_default();
    let pattern = pattern.trim_start_matches("/v1").trim_matches('/').to_string();
    let path: Vec<&str> = pattern.split('/').filter(|p| !p.starts_with(':')).collect();
    let real = req.uri().path().trim_start_matches("/v1").trim_matches('/').to_string();
    let id = pattern.split('/').zip(real.split('/')).find(|(p, _)| p.starts_with(':')).map(|(_, r)| r.to_string());

    let (mut parts, body) = req.into_parts();
    // Who it is. If they are nobody, whatever they asked for says so better.
    let who = TenantContext::from_request_parts(&mut parts, &st).await.ok();
    if let (Some(t), Some(needs)) = (&who, capability(&method, &path)) {
        if let Some(user) = t.subject {
            let user = st.store.get_user(t.tenant_id, user).await.ok().flatten();
            let user = user.filter(|u| u.state == UserState::Active);
            if !user.is_some_and(|u| allows(&u.capabilities, needs)) {
                let why = format!("this needs the capability {needs}");
                return Problem::new(StatusCode::FORBIDDEN, "forbidden", why).into_response();
            }
            parts.extensions.insert(Granted(t.tenant_id));
        }
    }
    let changes = method != Method::GET;
    let as_admin = changes && AdminContext::from_request_parts(&mut parts, &st).await.is_ok();
    let from = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());

    let resp = next.run(Request::from_parts(parts, body)).await;
    if !changes || !resp.status().is_success() || is_routine(&path) {
        return resp;
    }
    let Some(TenantContext { tenant_id: tenant, subject }) = who else { return resp };
    let actor = match subject {
        Some(u) => format!("user:{u}"),
        None if as_admin => "admin".to_string(),
        None => "service".to_string(),
    };
    let (resp, said) = look_at(resp).await;
    let one = id.is_some() && !pattern.rsplit('/').next().is_some_and(|p| p.starts_with(':'));
    let text = |k: &str| said[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let id = id.or_else(|| text("id"));
    let deed = Deed {
        actor: from.map_or(actor.clone(), |ip| format!("{actor}@{ip}")),
        action: action(&method, &path, one),
        target: id.map_or_else(|| path.join("/"), |id| format!("{}/{id}", path[0])),
        name: ["number", "e164", "display_name", "name", "key", "to_ref"].iter().find_map(|k| text(k)),
        version: said["version"].as_u64(),
    };
    if let Err(e) = st.audit.record(tenant, deed).await {
        tracing::error!(error = %e, "COULD NOT RECORD A CHANGE in the activity log");
    }
    resp
}

/// Around `/admin/login`: a record of who got in, and who did not.
pub async fn logins(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let from = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
    let resp = next.run(req).await;
    let action = match resp.status() {
        StatusCode::OK => "admin.login",
        StatusCode::UNAUTHORIZED => "admin.login-refused",
        _ => return resp,
    };
    let deed = Deed {
        actor: format!("admin@{}", from.unwrap_or_else(|| "?".into())),
        action: action.into(),
        target: "admin".into(),
        name: None,
        version: None,
    };
    let tenant = Uuid::parse(ADMIN_DEV_TENANT).expect("a valid id");
    if let Err(e) = st.audit.record(tenant, deed).await {
        tracing::error!(error = %e, "COULD NOT RECORD A LOGIN in the activity log");
    }
    resp
}

/// The contract writes an action on a thing as `/calls/{id}:hold`, which the router cannot match:
/// make it `/calls/{id}/hold`.
pub fn plain_path(mut req: Request) -> Request {
    let path = req.uri().path();
    let Some((before, verb)) = path.strip_prefix("/v1/").and_then(|p| p.rsplit_once(':')) else { return req };
    if verb.is_empty() || !verb.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') || before.ends_with('/') {
        return req;
    }
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    if let Ok(uri) = format!("/v1/{before}/{verb}{query}").parse() {
        *req.uri_mut() = uri;
    }
    req
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_actions() {
        let a = |m, p: &[&str], one| action(&m, p, one);
        assert_eq!(a(Method::POST, &["extensions"], false), "extensions.create");
        assert_eq!(a(Method::PATCH, &["extensions"], false), "extensions.change");
        assert_eq!(a(Method::POST, &["extensions", "check-out"], true), "extensions.check-out");
        assert_eq!(a(Method::POST, &["billing", "exports"], false), "billing.exports.create");
    }

    #[test]
    fn verbs_after_a_colon() {
        let to = |p: &str| plain_path(Request::builder().uri(p).body(Body::empty()).unwrap()).uri().to_string();
        assert_eq!(to("/v1/calls/0192:hold"), "/v1/calls/0192/hold");
        assert_eq!(to("/v1/identities:authenticate?x=1"), "/v1/identities/authenticate?x=1");
        assert_eq!(to("/v1/calls/0192"), "/v1/calls/0192");
        assert_eq!(to("/provision/aa:bb"), "/provision/aa:bb");
    }

    #[test]
    fn what_it_takes() {
        assert_eq!(capability(&Method::POST, &["calls"]), Some("calls.originate"));
        assert_eq!(capability(&Method::POST, &["calls", "hold"]), Some("calls.control"));
        assert_eq!(capability(&Method::POST, &["users", "grant"]), Some("iam.manage"));
        assert_eq!(capability(&Method::GET, &["extensions"]), None);
        assert_eq!(capability(&Method::GET, &["extensions", "sip-credential"]), Some("numbering.manage"));
        assert_eq!(capability(&Method::GET, &["audit"]), Some("audit.view"));
    }
}
