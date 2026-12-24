//! `/v1/api-keys`: giving other programs access, and taking it away again. And OAuth, with which a
//! program asks for a key by itself: somebody signs in to the dashboard, sees what is asking, and says
//! what it may do.
//!
//! What the program gets in the end is a key like any other. It is listed and withdrawn in the same
//! place, and there is nothing to renew.

use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use commos_core::common::Timestamp;
use commos_core::entities::document::{ApiKey, Document};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::admin::AdminContext;
use super::calls::ListParams;
use super::documents::{failed, id_of};
use super::problem::Problem;
use crate::control::keys::{self, Allowed};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api-keys", get(list).post(create))
        .route("/api-keys/allow", get(asks).post(allow))
        .route("/api-keys/:id", delete(withdraw))
}

/// What a program needs before it has a key.
pub fn open_routes() -> Router<AppState> {
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(resource))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource))
        .route("/.well-known/oauth-authorization-server", get(server))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/token", post(token))
}

/// A key as others may see it.
fn shown(mut key: Value) -> Value {
    if let Some(k) = key.as_object_mut() {
        k.remove("hash");
    }
    key
}

async fn list(State(st): State<AppState>, a: AdminContext, Query(p): Query<ListParams>) -> Result<Json<Value>, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 200);
    let page = st.store.list_documents(ApiKey::TABLE, a.tenant_id, limit, p.cursor).await.map_err(failed)?;
    let items: Vec<Value> = page.items.into_iter().map(shown).collect();
    Ok(Json(json!({ "items": items, "next_cursor": page.next_cursor })))
}

#[derive(Deserialize)]
struct NewKey {
    name: String,
    capabilities: Vec<String>,
    #[serde(default)]
    expires_at: Option<Timestamp>,
}

async fn create(State(st): State<AppState>, a: AdminContext, Json(b): Json<NewKey>) -> Result<impl IntoResponse, Problem> {
    if let Some(p) = keys::problem(&b.name, &b.capabilities) {
        return Err(Problem::bad_request(p));
    }
    let (made, key) = st.keys.make(a.tenant_id, &b.name, b.capabilities, b.expires_at).await.map_err(failed)?;
    let mut said = shown(serde_json::to_value(made).unwrap_or_default());
    said["key"] = key.into();
    Ok((StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], Json(said)))
}

async fn withdraw(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<StatusCode, Problem> {
    match st.store.delete_document(ApiKey::TABLE, a.tenant_id, id_of(&id)?).await.map_err(failed)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found("no such key")),
    }
}

// ---- OAuth -------------------------------------------------------------------------------------

/// Where we are, in the words of whoever is asking.
pub(super) fn base(headers: &HeaderMap, uri: &Uri, encrypted: bool) -> String {
    let text = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    let host = text("host").or(uri.host()).unwrap_or("localhost");
    let https = encrypted || text("x-forwarded-proto").is_some_and(|p| p.eq_ignore_ascii_case("https"));
    format!("{}://{host}", if https { "https" } else { "http" })
}

/// In the extensions of a request that came over HTTPS.
#[derive(Clone, Copy)]
pub struct Encrypted;

/// The address of this server, which only the caller itself is told.
pub(super) struct Base(pub String);

#[axum::async_trait]
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Base {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(p: &mut axum::http::request::Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Base(base(&p.headers, &p.uri, p.extensions.get::<Encrypted>().is_some())))
    }
}

async fn resource(Base(at): Base) -> Json<Value> {
    Json(json!({
        "resource": format!("{at}/mcp"),
        "resource_name": "CommOS",
        "authorization_servers": [at],
        "bearer_methods_supported": ["header"],
    }))
}

async fn server(Base(at): Base) -> Json<Value> {
    Json(json!({
        "issuer": at,
        "authorization_endpoint": format!("{at}/oauth/authorize"),
        "token_endpoint": format!("{at}/oauth/token"),
        "registration_endpoint": format!("{at}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

fn oauth_error(error: &str, why: &str) -> Response {
    let said = Json(json!({ "error": error, "error_description": why }));
    (StatusCode::BAD_REQUEST, [(header::CACHE_CONTROL, "no-store")], said).into_response()
}

/// A program, as it introduces itself. Its client id is this in base64url: anybody can introduce
/// themselves as anything, so there is nothing to keep, and nothing to fill up.
#[derive(Serialize, Deserialize)]
struct Program {
    #[serde(rename = "client_name", default)]
    name: String,
    redirect_uris: Vec<String>,
}

const TOO_LONG: usize = 1000;

/// The host an answer goes to, or the app, if it is somewhere we would send one.
fn goes_to(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once(':')?;
    let ok = uri.len() <= TOO_LONG && !uri.contains('#') && uri.bytes().all(|b| b.is_ascii_graphic());
    let host = |rest: &str| {
        let host = rest.strip_prefix("//")?.split(['/', '?']).next()?.to_ascii_lowercase();
        // `https://claude.ai@evil.example` is not where it seems to go.
        (!host.is_empty() && !host.contains(['@', '\\'])).then_some(host)
    };
    if !ok {
        return None;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => host(rest),
        // Only to a program on the same computer, which nobody can listen in on.
        "http" => host(rest).filter(|h| {
            let name = if h.starts_with('[') { h.split_inclusive(']').next() } else { h.split(':').next() };
            matches!(name, Some("localhost" | "127.0.0.1" | "[::1]"))
        }),
        // An app's own, such as `cursor://`. Not what a browser would run or open itself.
        s if ["javascript", "data", "vbscript", "file", "blob", "about", "view-source", "ws", "wss", "ftp", "filesystem"].contains(&s) => None,
        s => rest.starts_with('/').then(|| format!("{s}:")),
    }
}

/// `http://localhost:53/x` without the port: a program on the same computer takes whichever is free.
fn portless(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("http://") else { return uri.into() };
    let at = rest.find(['/', '?']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(at);
    let end = host.rfind(':').filter(|i| host[*i + 1..].bytes().all(|b| b.is_ascii_digit())).unwrap_or(host.len());
    format!("http://{}{path}", &host[..end])
}

async fn register(Json(mut p): Json<Program>) -> Response {
    if p.redirect_uris.is_empty() || p.redirect_uris.len() > 8 || p.redirect_uris.iter().any(|u| goes_to(u).is_none()) {
        return oauth_error("invalid_redirect_uri", "redirect_uris must be https addresses, or on the same computer");
    }
    p.name = p.name.chars().filter(|c| !c.is_control()).take(60).collect::<String>().trim().to_string();
    let id = B64.encode(serde_json::to_vec(&p).unwrap_or_default());
    let said = Json(json!({
        "client_id": id,
        "client_name": p.name,
        "redirect_uris": p.redirect_uris,
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    }));
    (StatusCode::CREATED, [(header::CACHE_CONTROL, "no-store")], said).into_response()
}

/// What a program asks with.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Asked {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: String,
    #[serde(default)]
    response_type: String,
    #[serde(default)]
    code_challenge: String,
    #[serde(default)]
    code_challenge_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
}

enum Wrong {
    /// Nobody to tell but whoever is looking.
    Here(&'static str),
    /// Something the program can be told.
    There(&'static str),
}

/// Who is asking, and where the answer goes.
fn who_asks(a: &Asked) -> Result<(String, String), Wrong> {
    let p: Option<Program> = B64.decode(&a.client_id).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let p = p.ok_or(Wrong::Here("the program that sent you here has not introduced itself"))?;
    let to = goes_to(&a.redirect_uri).filter(|_| p.redirect_uris.iter().any(|u| portless(u) == portless(&a.redirect_uri)));
    let to = to.ok_or(Wrong::Here("the program that sent you here wants the answer sent somewhere it did not say before"))?;
    if a.response_type != "code" {
        return Err(Wrong::There("unsupported_response_type"));
    }
    if a.code_challenge_method != "S256" || a.code_challenge.len() != 43 {
        return Err(Wrong::There("invalid_request"));
    }
    let name = if p.name.is_empty() { to.clone() } else { p.name };
    Ok((name, to))
}

pub(super) fn encoded(s: &str) -> String {
    s.bytes().fold(String::new(), |mut o, b| {
        match b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            true => o.push(b as char),
            false => o.push_str(&format!("%{b:02X}")),
        }
        o
    })
}

/// The address that takes an answer back to the program.
fn answer(a: &Asked, base: &str, key: &str, value: &str) -> String {
    let join = if a.redirect_uri.contains('?') { '&' } else { '?' };
    let state = a.state.as_ref().map(|s| format!("&state={}", encoded(s))).unwrap_or_default();
    format!("{}{join}{key}={}{state}&iss={}", a.redirect_uri, encoded(value), encoded(base))
}

/// Somebody has been sent here by a program that wants access. The dashboard, which they have to sign
/// in to, asks them.
async fn authorize(Base(at): Base, Query(a): Query<Asked>) -> Response {
    match who_asks(&a) {
        Ok(_) => {
            let q = [("client_id", &a.client_id), ("redirect_uri", &a.redirect_uri), ("code_challenge", &a.code_challenge)];
            let q = q.map(|(k, v)| format!("{k}={}", encoded(v))).join("&");
            let state = a.state.as_ref().map(|s| format!("&state={}", encoded(s))).unwrap_or_default();
            Redirect::to(&format!("/dashboard#allow?{q}{state}")).into_response()
        }
        Err(Wrong::There(e)) => Redirect::to(&answer(&a, &at, "error", e)).into_response(),
        Err(Wrong::Here(why)) => (StatusCode::BAD_REQUEST, format!("This did not work: {why}.\n")).into_response(),
    }
}

#[derive(Deserialize)]
struct Decision {
    #[serde(flatten)]
    asked: Asked,
    /// What it may do, unless it is refused.
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    refuse: bool,
}

/// Who is asking, as the dashboard passes it on.
fn who_asked(a: &mut Asked) -> Result<(String, String), Problem> {
    a.response_type = "code".into();
    a.code_challenge_method = "S256".into();
    who_asks(a).map_err(|(Wrong::Here(w) | Wrong::There(w))| Problem::bad_request(w))
}

/// `GET /v1/api-keys/allow`: what is asking for access, and where the answer would go.
async fn asks(_: AdminContext, Query(mut a): Query<Asked>) -> Result<Json<Value>, Problem> {
    let (name, to) = who_asked(&mut a)?;
    Ok(Json(json!({ "asks": name, "to": to })))
}

/// `POST /v1/api-keys/allow`: what somebody has decided about it.
async fn allow(State(st): State<AppState>, a: AdminContext, Base(at): Base, Json(mut d): Json<Decision>) -> Result<Json<Value>, Problem> {
    let (name, _) = who_asked(&mut d.asked)?;
    if d.refuse {
        return Ok(Json(json!({ "go": answer(&d.asked, &at, "error", "access_denied") })));
    }
    let capabilities = d.capabilities;
    if let Some(p) = keys::problem(&name, &capabilities) {
        return Err(Problem::bad_request(p));
    }
    let Asked { client_id, redirect_uri, code_challenge: challenge, .. } = d.asked.clone();
    let code = st.keys.allow(Allowed { tenant: a.tenant_id, name: name.clone(), capabilities, client_id, redirect_uri, challenge });
    Ok(Json(json!({ "name": name, "go": answer(&d.asked, &at, "code", &code) })))
}

#[derive(Deserialize)]
struct Collect {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    code_verifier: String,
}

async fn token(State(st): State<AppState>, Form(c): Form<Collect>) -> Response {
    if c.grant_type != "authorization_code" {
        return oauth_error("unsupported_grant_type", "only authorization_code is; keys do not have to be renewed");
    }
    match st.keys.collect(&c.code, &c.client_id, c.redirect_uri.as_deref(), &c.code_verifier).await {
        Ok(Some((k, key))) => {
            tracing::info!(name = %k.name, "a program collected its key");
            let said = Json(json!({ "access_token": key, "token_type": "Bearer" }));
            ([(header::CACHE_CONTROL, "no-store")], said).into_response()
        }
        Ok(None) => oauth_error("invalid_grant", "the code is wrong, used or too old; ask again"),
        Err(e) => failed(e).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_an_answer_may_go() {
        let to = |u| goes_to(u);
        assert_eq!(to("https://claude.ai/api/mcp/auth_callback").as_deref(), Some("claude.ai"));
        assert_eq!(to("http://localhost:3118/callback").as_deref(), Some("localhost:3118"));
        assert_eq!(to("http://[::1]:9/").as_deref(), Some("[::1]:9"));
        assert_eq!(to("cursor://anysphere.cursor-mcp/oauth/callback").as_deref(), Some("cursor:"));
        for bad in [
            "http://evil.example/cb", "http://localhost.evil.example/", "https://claude.ai@evil.example/", "javascript:/alert(1)",
            "JavaScript://x/%0aalert(1)", "data:text/html,x", "https:///x", "https://a.example/#x", "https://a.example/ x", "x", "",
            "https://claude.ai\\@evil.example/",
        ] {
            assert_eq!(to(bad), None, "{bad}");
        }
        assert_eq!(portless("http://localhost:3118/callback"), "http://localhost/callback");
        assert_eq!(portless("http://[::1]/x"), "http://[::1]/x");
        assert_eq!(portless("https://a.example:1/"), "https://a.example:1/");
    }

    #[test]
    fn answers() {
        let a = Asked { redirect_uri: "https://a.example/cb?x=1".into(), state: Some("a b&c".into()), ..Default::default() };
        assert_eq!(answer(&a, "http://box", "code", "z"), "https://a.example/cb?x=1&code=z&state=a%20b%26c&iss=http%3A%2F%2Fbox");
    }
}
