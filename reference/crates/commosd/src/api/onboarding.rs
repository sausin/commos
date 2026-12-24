//! `/v1/onboarding` — the admin setup wizard's brain, whose pages are `setup.js` in the dashboard.
//!
//! The goal is **rapid onboarding**: detect the network, discover phones, and propose good
//! defaults so the operator confirms rather than fills in forms. Everything here is comms
//! *management*, not SIP mechanics.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::response::Redirect;
use axum::Json;
use serde::{Deserialize, Serialize};

use commos_core::common::Uuid;
use commos_core::entities::extension::Extension;

use super::admin::AdminContext;
use super::auth::TenantContext;
use super::problem::Problem;
use crate::control::onboarding::{
    self, Environment, EnvironmentProfile, MacBinding, OnboardingSuggestion, RebootOutcome,
    RebootTarget,
};
use crate::state::AppState;
use crate::store::Tx;

/// `GET /v1/onboarding/environments` — the deployment kinds and their default profiles.
pub async fn list_environments(_tenant: TenantContext) -> Json<Vec<EnvironmentProfile>> {
    Json(onboarding::profiles())
}

#[derive(Deserialize)]
pub struct SuggestParams {
    /// office | hospitality | hospital | home
    pub environment: String,
    /// How many phones/devices will be deployed.
    #[serde(default)]
    pub devices: u32,
    /// SIP/DNS domain to use in provisioning records.
    pub domain: Option<String>,
    /// The HTTP port CommOS serves on (for the provisioning URL). Defaults to 8080.
    pub http_port: Option<u16>,
    /// The SIP UDP port (for the DNS SRV record). Defaults to 5060.
    pub sip_port: Option<u16>,
    /// Which host interface (by name, e.g. `eth0`) to align the phone plan on. When the host
    /// has more than one NIC the wizard offers this so the right subnet is picked. Omit to use
    /// the primary outbound interface.
    pub interface: Option<String>,
    /// Point phones at HTTPS/SIPS instead of plain HTTP/SIP-UDP. Defaults to `false` — a
    /// self-signed cert is rejected by most LAN phones, so SSL is opt-in (see the guide's advice).
    #[serde(default)]
    pub tls: bool,
}

/// `GET /v1/onboarding/suggest` — the full auto-detected suggestion for one round-trip setup.
pub async fn suggest(
    State(st): State<AppState>,
    _tenant: TenantContext,
    Query(p): Query<SuggestParams>,
) -> Result<Json<OnboardingSuggestion>, Problem> {
    let env = Environment::parse(&p.environment)
        .ok_or_else(|| Problem::bad_request("unknown environment (office|hospitality|hospital|home)"))?;
    let domain = p.domain.unwrap_or_else(|| "commos.local".to_string());
    let http_port = p.http_port.unwrap_or(8080);
    let sip_port = p.sip_port.unwrap_or(5060);
    let mut found = onboarding::suggest(
        env,
        p.devices,
        &domain,
        http_port,
        sip_port,
        p.interface.as_deref(),
        p.tls,
    );
    if let Some(at) = st.secure_address() {
        found.provisioning = found.provisioning.at(&at);
    }
    Ok(Json(found))
}

/// Body for `POST /v1/onboarding/apply` — the operator's confirmed choice.
#[derive(Deserialize)]
pub struct ApplyBody {
    pub environment: String,
    #[serde(default)]
    pub devices: u32,
    /// The chosen starting series (defaults to the suggested one for the environment/fleet).
    pub series_start: Option<String>,
    /// SIP domain woven into each extension's route (`sip:<number>@<domain>`). Defaults to
    /// `commos.local`.
    pub domain: Option<String>,
    /// Explicit phone↔extension alignment the operator confirmed in the wizard: each entry pins a
    /// MAC to an extension number. When present these win over ARP-order guessing, so a phone
    /// lands on exactly the number the operator chose. Omit to keep the auto-bind behaviour.
    #[serde(default)]
    pub bindings: Vec<MacBinding>,
    /// Without any `bindings`, give the phones that were found the first numbers. Send `false` if
    /// somebody has looked at them and wants none.
    #[serde(default = "yes")]
    pub auto_bind: bool,
}

fn yes() -> bool {
    true
}

/// What `apply` created.
#[derive(Serialize)]
pub struct ApplyOutcome {
    pub users_created: usize,
    pub extensions_created: usize,
    pub devices_created: usize,
    pub routes_created: usize,
    pub extensions: Vec<String>,
    /// Human-readable description of where this was persisted (e.g. the SQLite file path), so the
    /// operator knows exactly where their configuration now lives.
    pub storage_location: String,
}

/// `POST /v1/onboarding/apply` — mint the people, extensions, routes, and phones the operator
/// confirmed, in one transaction. Discovered phones are bound to extensions so they can
/// auto-provision (`/provision/{mac}.cfg`). Numbers there already are left as they are, except that one
/// without a phone gets the phone it is bound to here. Privileged: requires an admin (see [`AdminContext`]).
pub async fn apply(
    State(st): State<AppState>,
    admin: AdminContext,
    Json(body): Json<ApplyBody>,
) -> Result<Json<ApplyOutcome>, Problem> {
    let env = Environment::parse(&body.environment)
        .ok_or_else(|| Problem::bad_request("unknown environment"))?;
    if body.devices > 10_000 || (body.devices == 0 && body.bindings.is_empty()) {
        return Err(Problem::bad_request("devices must be between 1 and 10000"));
    }
    let series = body
        .series_start
        .unwrap_or_else(|| onboarding::suggest_extension_plan(env, body.devices).recommended_series);
    let domain = body.domain.unwrap_or_else(|| "commos.local".to_string());

    let mut built =
        onboarding::build_entities(admin.tenant_id, body.devices, &series, &domain, &body.bindings);
    if !body.auto_bind && body.bindings.is_empty() {
        built.devices.clear();
        built.extensions.iter_mut().for_each(|e| e.mac = None);
    }
    let existing = extensions_by_number(&st, admin.tenant_id).await?;
    // The three lists run in parallel; a device belongs to the user of its number.
    let there: Vec<bool> = built.extensions.iter().map(|e| existing.contains_key(&e.number)).collect();
    let mut adopted = Vec::new();
    for (new, _) in built.extensions.iter().zip(&there).filter(|(_, there)| **there) {
        let old = &existing[&new.number];
        if let (Some(mac), None) = (&new.mac, &old.mac) {
            let mut e = old.clone();
            e.mac = Some(mac.clone());
            if new.label.is_some() {
                e.rename(new.label.clone());
            }
            e.base.touch();
            adopted.push(e);
        }
    }
    let gone: Vec<_> = built.users.iter().zip(&there).filter(|(_, t)| **t).map(|(u, _)| u.base.id).collect();
    built.devices.retain_mut(|d| {
        if d.assigned_user_id.is_some_and(|u| gone.contains(&u)) {
            d.assigned_user_id = None;
            return adopted.iter().any(|e| e.mac == d.mac);
        }
        true
    });
    fn only_new<T>(all: &mut Vec<T>, there: &[bool]) {
        let mut at = there.iter();
        all.retain(|_| !at.next().expect("as many"));
    }
    only_new(&mut built.users, &there);
    only_new(&mut built.extensions, &there);
    only_new(&mut built.routes, &there);
    let outcome = ApplyOutcome {
        users_created: built.users.len(),
        extensions_created: built.extensions.len(),
        devices_created: built.devices.len(),
        routes_created: built.routes.len(),
        extensions: built.extensions.iter().map(|e| e.number.clone()).collect(),
        storage_location: st.storage_location.clone(),
    };
    let extension_numbers: Vec<String> = built.extensions.iter().map(|e| e.number.clone()).collect();
    st.store
        .commit(Tx {
            users: built.users,
            extensions: built.extensions.into_iter().chain(adopted).collect(),
            devices: built.devices,
            routes: built.routes,
            ..Default::default()
        })
        .await
        .map_err(|e| Problem::internal(e.to_string()))?;
    // Mint each phone's SIP secret so they can authenticate and auto-provision.
    for number in &extension_numbers {
        st.provisioning
            .ensure_credential(admin.tenant_id, number)
            .await
            .map_err(|e| Problem::internal(e.to_string()))?;
    }
    tracing::info!(
        extensions = outcome.extensions_created,
        phones_bound = outcome.devices_created,
        bindings_requested = body.bindings.len(),
        "onboarding apply: created {} extensions, {} phone(s) bound to a MAC for auto-provisioning",
        outcome.extensions_created,
        outcome.devices_created
    );
    Ok(Json(outcome))
}

async fn extensions_by_number(st: &AppState, tenant: Uuid) -> Result<HashMap<String, Extension>, Problem> {
    let (mut all, mut cursor) = (HashMap::new(), None);
    loop {
        let page =
            st.store.list_extensions(tenant, 200, cursor).await.map_err(|e| Problem::internal(e.to_string()))?;
        all.extend(page.items.into_iter().map(|e| (e.number.clone(), e)));
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(all);
        }
    }
}

/// Body for `POST /v1/onboarding/reboot`.
#[derive(Deserialize)]
pub struct RebootBody {
    /// Interface to send from (so the nudge egresses the LAN the phones are on). Omit for primary.
    pub interface: Option<String>,
    /// The phones' SIP port (where they listen). Defaults to 5060.
    pub phone_sip_port: Option<u16>,
    /// The phones to nudge, by IP. Omit/empty to sweep every likely phone discovered on the
    /// selected interface (from the ARP table).
    #[serde(default)]
    pub targets: Vec<RebootTarget>,
}

/// `POST /v1/onboarding/reboot` — ask the phones to reboot and re-fetch their config now, via an
/// unsolicited SIP `check-sync` NOTIFY. This is the "make them functional" button: after apply,
/// the handsets come back registered on their new extension without a manual power-cycle.
/// Privileged: requires an admin. Note it only nudges phones that already know CommOS is their
/// provisioning server (DHCP option 66, or a prior config) — a never-configured phone still needs
/// that pointer first.
pub async fn reboot(
    State(st): State<AppState>,
    _admin: AdminContext,
    Json(body): Json<RebootBody>,
) -> Result<Json<RebootOutcome>, Problem> {
    // Resolve the source IP from the chosen interface so the packet leaves the right NIC.
    let interfaces = onboarding::list_interfaces();
    let chosen = body
        .interface
        .as_deref()
        .and_then(|name| interfaces.iter().find(|i| i.name == name))
        .or_else(|| interfaces.iter().find(|i| i.is_primary))
        .or_else(|| interfaces.first());
    let src_ip = chosen.and_then(|i| i.ipv4.parse().ok());

    // Targets: the caller's explicit list, else every likely phone discovered on the chosen
    // interface (fall back to all interfaces when none was resolved).
    let targets: Vec<RebootTarget> = if !body.targets.is_empty() {
        body.targets
    } else {
        onboarding::discovered_devices()
            .into_iter()
            .filter(|d| d.likely_phone)
            .filter(|d| chosen.map(|c| c.name == d.interface).unwrap_or(true))
            .map(|d| RebootTarget { ip: d.ip, number: None })
            .collect()
    };

    let phone_sip_port = body.phone_sip_port.unwrap_or(5060);
    let our_sip_port = st.sip_port;
    // A few small datagrams; do the blocking socket work off the async runtime.
    let outcome = tokio::task::spawn_blocking(move || {
        onboarding::reboot_phones(src_ip, &targets, our_sip_port, phone_sip_port)
    })
    .await
    .map_err(|e| Problem::internal(e.to_string()))?;
    Ok(Json(outcome))
}

/// Body for `POST /v1/onboarding/reboot-extension`.
#[derive(Deserialize)]
pub struct RebootExtensionBody {
    /// The extension number whose currently-registered phone should reboot + re-provision.
    pub number: String,
}

/// The result of a single-extension reboot.
#[derive(Serialize)]
pub struct RebootExtensionOutcome {
    pub number: String,
    pub rebooted: bool,
    /// True when the phone challenged the NOTIFY and CommOS answered with its SIP credential
    /// (the Grandstream path); false when it accepted the unauthenticated nudge.
    pub authenticated: bool,
}

/// `POST /v1/onboarding/reboot-extension` — reboot the phone currently **registered** as `number`
/// and make it re-fetch its config, via a `check-sync;reboot=true` NOTIFY sent to its registered
/// contact. Unlike the discovery sweep, this answers a digest challenge with the extension's own
/// SIP credential, so it works on phones that authenticate NOTIFY (Grandstream) — the reliable
/// path for guest check-in/checkout, where re-provisioning restores the locked baseline.
/// Privileged: requires an admin.
pub async fn reboot_extension(
    State(st): State<AppState>,
    admin: AdminContext,
    Json(body): Json<RebootExtensionBody>,
) -> Result<Json<RebootExtensionOutcome>, Problem> {
    use crate::sip::reboot::RebootResult;
    let number = body.number.trim().to_string();
    if number.is_empty() {
        return Err(Problem::bad_request("number is required"));
    }
    match st.refresher.restart(admin.tenant_id, &number).await {
        RebootResult::NotRegistered => {
            Err(Problem::not_found(format!("extension {number} is not registered — power the phone on so it registers first")))
        }
        RebootResult::Unreachable(why) => Err(Problem::internal(why)),
        RebootResult::Challenged => Err(Problem::internal(format!(
            "extension {number} demanded SIP NOTIFY authentication but no credential is on file to answer it"
        ))),
        RebootResult::Sent { authenticated } => Ok(Json(RebootExtensionOutcome {
            number,
            rebooted: true,
            authenticated,
        })),
    }
}

/// `GET /onboarding` — the setup wizard, which is a part of the dashboard.
pub async fn wizard() -> Redirect {
    Redirect::to("/dashboard#setup")
}
