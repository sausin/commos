//! API Gateway (Volume 3: AuthN/Z, request→command, the OpenAPI surface).
//!
//! Routes are mounted under `/v1` to match the frozen OpenAPI `servers` base
//! (`https://{host}/v1`). Operational signals and non-normative introspection live
//! outside `/v1` so they can never be confused for the versioned contract.

pub mod admin;
pub mod agents;
pub mod auth;
pub mod call_flows;
pub mod calls;
pub mod cdrs;
pub mod channels;
pub mod config;
pub mod ivrs;
pub mod dashboard;
pub mod directory;
pub mod conferences;
mod documents;
mod guard;
#[cfg(feature = "tls")]
pub mod https;
mod platform;
mod streams;
mod system;
#[cfg(test)]
mod tests_v1;
mod updates;
pub mod health;
pub mod introspect;
mod keys;
mod look;
mod mcp;
pub mod messages;
pub mod objects;
pub mod onboarding;
pub mod peer;
pub mod presence;
pub mod problem;
pub mod provision;
pub mod queues;
pub mod recordings;
pub mod registrations;
pub mod ringing;
pub mod threads;
pub mod trunking;
pub mod video_rooms;
pub mod voicemail;
pub mod webhooks;
pub mod webphone;

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use base64::Engine;
use tower_http::trace::TraceLayer;

use crate::state::AppState;

/// Middleware: count every handled HTTP request into the metrics registry.
async fn count_request(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    st.metrics.inc_http();
    next.run(req).await
}

/// Middleware gating the **operator console** — the browser-facing surfaces (`/dashboard`,
/// `/onboarding`, `/metrics`, `/info`, `/_introspect/*`) that sit outside the bearer-authenticated
/// `/v1` contract and used to be fully open. Secure by default:
///
/// - **Admin password configured:** require HTTP Basic auth whose password matches it (the browser
///   shows a login prompt; the username is ignored, the password is what's checked). This is the
///   *same* secret used for `/admin/login`, so one credential guards both viewing and acting — and
///   makes aligning full API auth later a smaller step. `scripts/install.sh` generates a strong
///   random one by default.
/// - **Dev mode (no admin password):** trust only loopback/LAN peers so local bring-up stays
///   zero-config, while the public internet is refused outright (a page that leaks call metadata
///   must never be open to the world just because a password wasn't set).
///
/// `/livez` and `/readyz` are deliberately *not* behind this (load balancers probe them
/// unauthenticated), and `/provision/:file` keeps its own trusted-peer gate.
async fn console_guard(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let mut resp = console(st, peer, req, next).await;
    // Nobody else's page may show this one inside it, to have somebody press its buttons unawares.
    resp.headers_mut().insert(header::X_FRAME_OPTIONS, header::HeaderValue::from_static("DENY"));
    resp
}

async fn console(st: AppState, peer: SocketAddr, req: axum::extract::Request, next: Next) -> Response {
    let admin = &st.admin;
    if admin.is_dev_mode() {
        // No credential to demand — admit trusted peers, refuse the public internet outright
        // (a Basic prompt would be misleading when nothing could satisfy it).
        if crate::net::is_trusted_ip(&peer.ip()) {
            return next.run(req).await;
        }
        return (
            StatusCode::FORBIDDEN,
            "operator console is restricted to the local network until an admin_password is set\n",
        )
            .into_response();
    }
    // Configured: require HTTP Basic auth matching the admin password.
    if basic_auth_password(req.headers()).is_some_and(|pw| admin.verify_password(&pw)) {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"CommOS\"")],
        "authentication required\n",
    )
        .into_response()
}

/// Extract the password from an `Authorization: Basic base64("user:pass")` header, or `None` if it
/// is absent/malformed. The password is everything after the first `:` (a password may itself
/// contain colons).
fn basic_auth_password(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let b64 = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))?
        .trim();
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let creds = String::from_utf8(decoded).ok()?;
    creds.split_once(':').map(|(_, pass)| pass.to_string())
}

/// Build the application router.
pub fn router(state: AppState) -> Router {
    // The versioned contract surface (Volume 4). Every route here is bearer-authenticated
    // and tenant-scoped via the `TenantContext` extractor.
    // The contract's actions, `/calls/{id}:hold`, are mounted as `/calls/:id/hold`, which is what
    // `guard::plain_path` makes of them.
    let v1 = Router::new()
        .route("/calls", get(calls::list_calls).post(calls::create_calls))
        .route("/calls/:id", get(calls::get_call).patch(calls::patch_call))
        .route("/calls/:id/hold", post(calls::hold_call))
        .route("/calls/:id/resume", post(calls::resume_call))
        .route("/calls/:id/hangup", post(calls::hangup_call))
        .route("/calls/:id/transfer", post(calls::transfer_call))
        .route("/calls/:id/add", post(calls::add_to_call))
        // Messaging workload — peers of Call on the same substrate (voice is one workload).
        .route("/channels", get(channels::list_channels).post(channels::create_channel))
        .route("/channels/:id", get(channels::get_channel))
        .route("/threads", get(threads::list_threads).post(threads::create_thread))
        .route("/threads/:id", get(threads::get_thread))
        .route("/messages", get(messages::list_messages).post(messages::create_message))
        .route("/messages/:id", get(messages::get_message))
        // Real-time workloads — video rooms and presence, same substrate again.
        .route("/video-rooms", get(video_rooms::list_video_rooms).post(video_rooms::create_video_room))
        .route("/video-rooms/:id", get(video_rooms::get_video_room))
        .route("/presence", get(presence::list_presence).post(presence::set_presence))
        .route("/presence/:id", get(presence::get_presence))
        // Device registrations — ephemeral in-memory state (not the durable store).
        .route("/registrations", get(registrations::list_registrations).post(registrations::create_registration))
        .route("/registrations/:id", get(registrations::get_registration).delete(registrations::delete_registration))
        // Billing — CDRs are produced by the platform on call end (read-only).
        .route("/cdrs", get(cdrs::list_cdrs))
        .route("/cdrs/:id", get(cdrs::get_cdr))
        // Contact-centre — call queues, agents, and enqueue (ACD).
        .route("/queues", get(queues::list_queues).post(queues::create_queue))
        .route("/queues/:id", get(queues::get_queue).patch(queues::patch_queue).delete(queues::delete_queue))
        .route("/queues/:id/enqueue", post(queues::enqueue_call))
        // Multi-destination routing — ring groups (fan-out) and per-extension forwarding /
        // follow-me. Reads tenant-scoped; writes admin-gated (config resources).
        .route("/ring-groups", get(ringing::list_ring_groups).post(ringing::create_ring_group))
        .route(
            "/ring-groups/:id",
            get(ringing::get_ring_group).patch(ringing::patch_ring_group).delete(ringing::delete_ring_group),
        )
        .route("/forwardings", get(ringing::list_forwardings).post(ringing::create_forwarding))
        .route(
            "/forwardings/:id",
            get(ringing::get_forwarding).patch(ringing::patch_forwarding).delete(ringing::delete_forwarding),
        )
        // Routing programs — versioned CallFlows (publish/rollback) and IVR menu nodes.
        // `:action` sub-paths (`/publish`, `/rollback`) mirror the frozen `{id}:publish`.
        .merge(conferences::routes())
        .merge(documents::routes::<commos_core::entities::document::Policy>())
        .merge(documents::routes::<commos_core::entities::document::Automation>())
        .merge(documents::routes::<commos_core::entities::document::Capability>())
        .merge(documents::routes::<commos_core::entities::document::CostCentre>())
        .merge(documents::routes::<commos_core::entities::document::Department>())
        .merge(platform::routes())
        .merge(system::routes())
        .merge(keys::routes())
        .merge(streams::routes())
        .merge(updates::routes())
        .route("/call-flows", get(call_flows::list_call_flows).post(call_flows::create_call_flow))
        .route(
            "/call-flows/:id",
            get(call_flows::get_call_flow).patch(call_flows::patch_call_flow).delete(call_flows::delete_call_flow),
        )
        .route("/call-flows/:id/publish", post(call_flows::publish_call_flow))
        .route("/call-flows/:id/rollback", post(call_flows::rollback_call_flow))
        .route("/call-flows/:id/revisions", get(call_flows::list_call_flow_revisions))
        .route("/ivrs", get(ivrs::list_ivrs).post(ivrs::create_ivr))
        .route("/ivrs/:id", get(ivrs::get_ivr).patch(ivrs::patch_ivr).delete(ivrs::delete_ivr))
        // PSTN / SIP trunking — carriers, gateways, trunks (outbound), and inbound DIDs.
        .route("/carriers", get(trunking::list_carriers).post(trunking::create_carrier))
        .route("/carriers/:id", get(trunking::get_carrier).patch(trunking::patch_carrier).delete(trunking::delete_carrier))
        .route("/gateways", get(trunking::list_gateways).post(trunking::create_gateway))
        .route("/lamps", get(calls::lamps))
        .route("/parked-calls", get(calls::parked_calls))
        .route("/call-flow-status", get(call_flows::call_flow_status))
        .route("/gateway-status", get(trunking::gateway_status))
        .route("/gateways/:id", get(trunking::get_gateway).patch(trunking::patch_gateway).delete(trunking::delete_gateway))
        .route("/trunks", get(trunking::list_trunks).post(trunking::create_trunk))
        .route("/trunks/:id", get(trunking::get_trunk).patch(trunking::patch_trunk).delete(trunking::delete_trunk))
        .route("/dids", get(trunking::list_dids).post(trunking::create_did))
        .route("/dids/:id", get(trunking::get_did).patch(trunking::patch_did).delete(trunking::delete_did))
        .route("/agents", get(agents::list_agents).post(agents::set_agent_state))
        .route("/agents/:id", get(agents::get_agent))
        // Admin onboarding wizard — auto-detected suggestions + one-click apply.
        .route("/onboarding/environments", get(onboarding::list_environments))
        .route("/onboarding/suggest", get(onboarding::suggest))
        .route("/onboarding/apply", post(onboarding::apply))
        .route("/onboarding/reboot", post(onboarding::reboot))
        .route("/onboarding/reboot-extension", post(onboarding::reboot_extension))
        // Config-as-code (pbx.yaml) export/import — CMOS-14-DEP-080/082.
        .route("/config", get(config::export_config).post(config::import_config))
        // Provisioning directory — people, phones, extensions, routes. Reads are
        // tenant-scoped; writes (create/patch/lifecycle/delete) require an admin.
        .route("/users", get(directory::list_users).post(directory::create_user))
        .route(
            "/users/:id",
            get(directory::get_user).patch(directory::patch_user).delete(directory::delete_user),
        )
        .route("/users/:id/activate", post(directory::activate_user))
        .route("/users/:id/deactivate", post(directory::deactivate_user))
        .route("/users/:id/suspend", post(directory::suspend_user))
        .route("/extensions", get(directory::list_extensions).post(directory::create_extension))
        .route(
            "/extensions/:id",
            get(directory::get_extension)
                .patch(directory::patch_extension)
                .delete(directory::delete_extension),
        )
        .route("/extensions/:id/phone", get(directory::get_phone))
        .route("/extensions/:id/check-in", post(directory::check_in))
        .route("/extensions/:id/check-out", post(directory::check_out))
        .route("/extensions/:id/sip-credential", get(directory::get_sip_credential))
        .route("/devices", get(directory::list_devices).post(directory::create_device))
        .route(
            "/devices/:id",
            get(directory::get_device).patch(directory::patch_device).delete(directory::delete_device),
        )
        .route("/devices/:id/approve", post(directory::approve_device))
        .route("/devices/:id/reject", post(directory::reject_device))
        .route("/devices/:id/retire", post(directory::retire_device))
        .route("/devices/:id/replace", post(directory::replace_device))
        .route("/routes", get(directory::list_routes).post(directory::create_route))
        .route(
            "/routes/:id",
            get(directory::get_route).patch(directory::patch_route).delete(directory::delete_route),
        )
        // Webhooks — subscribe HTTP endpoints to the event stream (writes admin-gated).
        .route("/webhooks", get(webhooks::list_webhooks).post(webhooks::create_webhook))
        .route("/webhooks/:id", get(webhooks::get_webhook).delete(webhooks::delete_webhook))
        // Object storage — recordings, voicemail, exports, diagnostics (blob + metadata).
        .route("/objects", get(objects::list_objects).post(objects::upload_object))
        .route("/objects/:id", get(objects::get_object).delete(objects::delete_object))
        .route("/objects/:id/content", get(objects::get_object_content))
        // Call recordings — captured audio + metadata (read-only; produced by the SIP plane).
        .route("/recordings", get(recordings::list_recordings))
        .route("/recordings/:id", get(recordings::get_recording))
        .route("/recordings/:id/content", get(recordings::get_recording_content))
        // Voicemails — captured audio + metadata (produced by the SIP plane on no-answer).
        // Read/mark-read only; `POST /voicemails/:id/read` clears the message-waiting state.
        .route("/voicemails", get(voicemail::list_voicemails))
        .route("/voicemails/:id", get(voicemail::get_voicemail))
        .route("/voicemails/:id/content", get(voicemail::get_voicemail_content))
        .route("/voicemails/:id/read", post(voicemail::mark_voicemail_read));

    // The operator console — browser-facing pages and operational/introspection endpoints that
    // leak call/config data. Gated by `console_guard` (Basic auth when an admin password is set;
    // LAN-only in dev mode). Kept off the `/v1` bearer surface but no longer wide open.
    let console = Router::new()
        // Live operations dashboard + setup wizard (self-contained HTML).
        .route("/dashboard", get(dashboard::dashboard))
        .route("/onboarding", get(onboarding::wizard))
        // Operational signals (Volume 15) — info + metrics leak topology/counters.
        .route("/info", get(health::info))
        .route("/metrics", get(health::metrics))
        // Non-normative introspection for bring-up/testing.
        .route("/_introspect/events", get(introspect::recent_events))
        .route("/_introspect/events/stream", get(introspect::stream_events))
        .layer(middleware::from_fn_with_state(state.clone(), console_guard));

    let v1 = v1
        .layer(middleware::from_fn_with_state(state.clone(), guard::guard))
        .layer(middleware::from_fn_with_state(state.clone(), around_v1));

    // Assistants use the same API, by way of tools.
    let ours: Router = Router::new().nest("/v1", v1.clone()).with_state(state.clone());
    let tools = post(move |st, from, at, headers, body| mcp::handle(ours.clone(), st, from, at, headers, body));

    let app = Router::new()
        .nest("/v1", v1)
        .route("/mcp", tools)
        .merge(keys::open_routes())
        // Admin authentication — login/logout/whoami gate the privileged setup operations
        // (onboarding apply, config import). Unauthenticated login; the rest need an admin.
        .route("/admin/login", post(admin::login::<AppState>).layer(middleware::from_fn_with_state(state.clone(), guard::logins)))
        .route("/admin/logout", post(admin::logout::<AppState>))
        .route("/admin/whoami", get(admin::whoami))
        // Liveness/readiness stay unauthenticated so load balancers can probe them.
        .route("/livez", get(health::livez))
        .route("/readyz", get(health::readyz))
        // A softphone in a page, and what it speaks SIP over. Both open: a phone signs in for itself.
        .route("/phone", get(webphone::page))
        .route("/sip", get(webphone::connect))
        .route("/look/:file", get(look::file))
        // Phone auto-provisioning (DHCP option 66 target; keeps its own trusted-peer gate).
        .route("/provision/:file", get(provision::provision))
        .route("/provision/:file/:name", get(provision::organisation_phonebook))
        .merge(console)
        .layer(middleware::from_fn_with_state(state.clone(), count_request))
        // Explicit request-body ceiling (was axum's implicit 2 MiB default). Large enough for a
        // reasonable object upload, small enough that no single request can buffer unbounded
        // memory; per-field length caps in the handlers bound the JSON surface more tightly.
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    // Ahead of the routes, which are chosen by the path.
    Router::new().fallback_service(tower::util::MapRequest::new(app, guard::plain_path))
}

/// The cursor of a list request.
#[derive(serde::Deserialize)]
struct Cursor {
    cursor: Option<String>,
}

/// Around every `/v1` request: turn away a cursor we did not give out, and make a change take
/// effect on the very next call.
async fn around_v1(State(state): State<AppState>, req: axum::extract::Request, next: Next) -> Response {
    if let Ok(Query(c)) = Query::<Cursor>::try_from_uri(req.uri()) {
        if let Err(e) = crate::store::Position::parse(c.cursor.as_deref()) {
            return problem::Problem::bad_request(e.to_string()).into_response();
        }
    }
    let changes = req.method() != axum::http::Method::GET;
    let resp = next.run(req).await;
    if changes {
        state.dial_tables.invalidate();
        state.webhooks.cache.invalidate();
        state.automations.cache.invalidate();
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_map(auth: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, auth.parse().unwrap());
        h
    }

    fn basic(creds: &str) -> String {
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(creds))
    }

    #[test]
    fn basic_auth_password_extracts_password() {
        assert_eq!(basic_auth_password(&header_map(&basic("admin:s3cr3t"))).as_deref(), Some("s3cr3t"));
        // Any username is accepted — only the password is checked downstream.
        assert_eq!(basic_auth_password(&header_map(&basic("ignored:pw"))).as_deref(), Some("pw"));
        // A password may itself contain colons.
        assert_eq!(basic_auth_password(&header_map(&basic("u:a:b:c"))).as_deref(), Some("a:b:c"));
    }

    #[test]
    fn basic_auth_password_rejects_malformed() {
        // Bearer, not Basic.
        assert_eq!(basic_auth_password(&header_map("Bearer abc")), None);
        // No colon in the decoded credential.
        assert_eq!(basic_auth_password(&header_map(&basic("nopassword"))), None);
        // Not valid base64.
        assert_eq!(basic_auth_password(&header_map("Basic !!!not-base64!!!")), None);
        // Absent header.
        assert_eq!(basic_auth_password(&HeaderMap::new()), None);
    }
}
