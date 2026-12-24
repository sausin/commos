//! `/provision` — phone auto-provisioning (the URL DHCP option 66 points at).
//!
//! The onboarding wizard tells the operator to set DHCP option 66 to
//! `http://<host>:<port>/provision/` (trailing slash so the phone joins the filename cleanly).
//! A freshly-booted phone appends its **own** filename — Grandstream fetches `cfg<mac>` and
//! `cfg<mac>.xml`, Snom `snomD345-<mac>.htm`, Yealink, Fanvil and the generic convention `<mac>.cfg` — and
//! gets a SIP account it can register with, zero-touch. DHCP option 67 is deliberately not used: phones derive the
//! filename themselves, and dnsmasq cannot expand a `{mac}` macro into option 67 anyway. This
//! handler accepts every one of those filename shapes ([`parse_provision_target`]).
//!
//! It is deliberately **unauthenticated**: a cold phone has no bearer token to present,
//! so it lives outside the `/v1` contract surface next to `/dashboard` and `/onboarding`.
//! A real deployment authenticates the request some other way (MACs are guessable) —
//! typically by mapping the requesting subnet/VLAN to a tenant and pinning the expected
//! MAC — but the reference implementation keeps it simple and single-tenant.
//!
//! ## Device ↔ Extension binding
//! The onboarding "apply" step binds a physical device to a SIP account by writing the
//! device's MAC (12 lowercase hex, no separators) into the **Extension's `mac`**. So the
//! lookup here is: normalise the requested MAC, then find the Extension with it — that
//! Extension *is* the phone's account (its `number` is the auth/username).
//!
//! ## Phonebook
//! `/provision/phonebook.xml` (Grandstream) and `/provision/yealink-phonebook.xml` list everybody
//! who is not `unlisted`; the configs point phones at theirs.
//!
//! ## Config format
//! The emitted config **format and Content-Type are vendor-specific**, keyed off the bound
//! `Device.vendor_key` (a lowercase OUI-derived key like `"yealink"`, `"grandstream"`,
//! `"polycom"`, `"unknown"`, set by onboarding). We render:
//!   * `yealink`     → Yealink-style `account.1.*` `.cfg`,
//!   * `grandstream` → a readable Grandstream `P`-value / parameter block,
//!   * `snom`        → Snom's XML ([`snom`]),
//!   * `fanvil`      → Fanvil's text form ([`fanvil`]),
//!   * anything else (polycom, unknown, no device) → the original generic vendor-neutral
//!     INI block as the fallback.
//!
//! The XML forms are served as `text/xml`, all others as `text/plain; charset=utf-8`.
//!
//! Vendor detection prefers the bound `Device.vendor_key`, and falls back to the requesting
//! phone's `User-Agent` when that key is missing or `unknown` (e.g. an OUI not yet in the
//! onboarding table) — so a handset still gets its native config rather than the generic block.
//! A real fleet may additionally negotiate the `Accept`/MIME type and hand back vendor-native
//! MIME types; this reference keeps the body as plain text.
//!
//! ## Secrets
//! The SIP password is a placeholder (`CHANGEME`): per-device credentials are not stored yet.
//! Real per-device secrets (and their rotation) come from Volume 9.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use commos_core::common::Uuid;
use commos_core::entities::device::Device;
use commos_core::entities::document::Organisation;
use commos_core::entities::extension::Extension;

use crate::state::AppState;

mod fanvil;
mod snom;
mod zones;

/// Placeholder SIP secret. Per-device credentials are not persisted yet; real secrets come
/// from Volume 9. Phones provisioned with this must have it overwritten before registering.
const PLACEHOLDER_SECRET: &str = "CHANGEME";

/// The feature code the phone's Message/voicemail key should dial to reach its own mailbox.
/// Matches the `*97` own-mailbox retrieval code the B2BUA answers (`sip/server.rs`), so a
/// provisioned handset's voicemail button works with no per-phone setup — the MWI lamp is
/// already driven by SIP NOTIFY; this makes the button actually dial retrieval.
const VOICEMAIL_ACCESS_CODE: &str = "*97";

/// All that the settings of a Snom or Fanvil phone are made from.
struct Phone<'a> {
    mac: &'a str,
    /// What it asked for, and what it says it is.
    file: &'a str,
    user_agent: Option<&'a str>,
    number: &'a str,
    name: &'a str,
    /// What the phone itself shows.
    shown: &'a str,
    secret: &'a str,
    connect: &'a Connect,
    ntp: &'a str,
    zone: Option<&'a str>,
    admin_password: Option<&'a str>,
    /// Where the phonebook is, such as `http://10.0.0.5:8080/provision`.
    base: Option<&'a str>,
    names: &'a [(String, String)],
    keys: &'a [(String, String)],
    /// Who signed our certificate.
    authority: Option<&'a str>,
    /// The operator's own settings, as name and value or as they wrote them.
    overlay: &'a [(String, String)],
    raw_overlay: &'a str,
}

/// How many extensions to pull per page while scanning for the MAC binding.
const PAGE_SIZE: usize = 200;

/// `GET /provision/:file` — serve a phone its SIP account config.
///
/// `file` is any filename a phone asks for — `<mac>.cfg`, bare `<mac>`, or Grandstream's
/// `cfg<mac>` / `cfg<mac>.xml` / `cfg<mac>.cfg`; the MAC may carry `:`/`-`/`.` separators and any
/// case. We parse out the MAC (and whether the XML form was requested), find the Extension bound
/// to it, and return the vendor's config. Panic-free: bad input → 404, store error → 500, both
/// as plain text a phone's log can surface.
pub(super) async fn provision(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    asked_at: super::keys::Base,
    Path(file): Path<String>,
) -> Response {
    // 0. Phone auto-provisioning hands back the extension's *real* SIP secret in cleartext, so
    //    it must never be reachable from the public internet — a guessed MAC would otherwise
    //    leak a working credential (registration hijack / toll fraud). Phones provision from the
    //    LAN, so restrict this to trusted (loopback/private) peers. An unknown peer fails closed.
    if !crate::api::peer::is_trusted_ip(&peer.ip()) {
        return text(
            StatusCode::FORBIDDEN,
            "provisioning is restricted to the local/private network\n".to_string(),
        );
    }

    // The phone identifies itself in the request User-Agent (e.g. "Grandstream GXP2170 …",
    // "Yealink SIP-T46S …"). We use it both to log which handset asked and as a vendor fallback
    // when the bound Device's stored vendor is unknown (e.g. an OUI not yet in the table).
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    if let Some(vendor) = file.to_ascii_lowercase().strip_suffix("phonebook.xml") {
        return phonebook(&st, st.owner(), vendor == "yealink-").await;
    }
    // Who signed our certificate, for phones to believe it.
    if file == "authority.crt" {
        return match st.certificates.authority_certificate() {
            Some(pem) => super::system::authority_file(pem),
            None => text(StatusCode::NOT_FOUND, "no certificate has been issued\n".into()),
        };
    }

    // 1. Parse the MAC (and requested format) out of the requested filename. Phones name their
    //    own config file — Grandstream fetches `cfg<mac>` / `cfg<mac>.xml`, Yealink and others
    //    `<mac>.cfg` — so we accept every one of those shapes rather than a single fixed name.
    let req = match parse_provision_target(&file) {
        Some(r) => r,
        None => {
            // Benign (favicon probes, path scans) but cheap to see; keep it at debug so it does
            // not drown the log, while still being available when chasing a provisioning issue.
            tracing::debug!(file = %file, "provisioning request ignored: filename is not a MAC address");
            return text(
                StatusCode::NOT_FOUND,
                format!("not a provisioning request: {file:?} is not a MAC address\n"),
            );
        }
    };
    let mac = req.mac;
    tracing::debug!(mac = %mac, wants_xml = req.wants_xml, "provisioning request received");

    // 2. Find the Extension bound to this MAC, and whose it is.
    let (org, account) = match find_owner(&st, &mac).await {
        Ok(Some(found)) => found,
        Ok(None) => {
            // A phone asked for a config but no extension is bound to its MAC. This is the most
            // common provisioning failure — and it used to be invisible: the phone got a 404 and
            // the daemon logged nothing. Warn (with the MAC) so it shows up in `journalctl -u
            // commosd`, and point at the fix (align it in onboarding, or set the extension label).
            tracing::warn!(
                mac = %mac,
                user_agent = ?user_agent,
                "provisioning: no extension is bound to this MAC — the phone cannot auto-provision. \
                 Align it in /onboarding (its number must be one that gets created). Returning 404."
            );
            return text(
                StatusCode::NOT_FOUND,
                format!("no account provisioned for {mac}\n"),
            );
        }
        Err(e) => {
            // Do not leak store internals to an unauthenticated caller.
            tracing::warn!(error = %e, mac = %mac, "provisioning lookup failed");
            return text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "provisioning temporarily unavailable\n".to_string(),
            );
        }
    };

    let tenant = account.base.tenant_id;

    // 3. Look up the Device bound to this MAC to learn its vendor and which person it belongs to.
    //    Absent device (or store error) is non-fatal: fall back to the generic vendor-neutral form
    //    rather than fail the phone. If the device is missing we simply treat the vendor as generic.
    let device = match find_device(&st, tenant, &mac).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, mac = %mac, "device lookup failed; using generic config");
            None
        }
    };
    // Resolve the vendor: the bound Device's stored `vendor_key` first, but fall back to the
    // request's User-Agent when that is missing or `unknown`. This is what makes a Grandstream
    // whose OUI wasn't recognised at onboarding still get its native config instead of the
    // generic INI block (which no desk phone can auto-provision from).
    let stored_vendor = device
        .as_ref()
        .map(|d| d.vendor_key.clone())
        .filter(|v| !v.trim().is_empty() && v != "unknown");
    let vendor = stored_vendor
        .or_else(|| {
            user_agent
                .as_deref()
                .and_then(vendor_from_user_agent)
                .map(str::to_string)
        })
        .or_else(|| req.of_snom.then(|| "snom".to_string()))
        .unwrap_or_else(|| "unknown".to_string());

    // The display name shown on the phone's LCD: the assigned person's name (set from the
    // operator's onboarding choice), falling back to `Ext <number>` when there is none.
    let own_name = match account.name() {
        Some(n) => n.to_string(),
        None => resolve_display_name(&st, tenant, device.as_ref(), &account.number).await,
    };
    // Whoever is checked in comes before it. What the phone shows can be another thing than who calls.
    let display_name = account.occupant.as_ref().map_or(own_name, |o| o.name.clone());
    let shown = account.occupant.as_ref().and_then(|o| o.display.clone()).unwrap_or_else(|| display_name.clone());
    st.refresher.fetched(tenant, &account.number);

    // 4. Registrar the phone should REGISTER against. Read optimistically from AppState;
    //    a real deployment may instead derive these from the request Host header.
    let registrar_host = st.phones_connect_to();
    let registrar_port = st.sip_port;
    let connect = Connect {
        domain: org.as_ref().map(domain_for),
        proxy: registrar_host.clone(),
        port: registrar_port,
        tls_port: st.sips_port.filter(|_| st.phone_encryption),
    };

    // 5. The phone's SIP secret — the real per-device credential minted during provisioning.
    //    Falls back to the placeholder only if none was generated (e.g. a hand-made extension).
    let secret = st
        .store
        .get_sip_credential(tenant, &account.number)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| PLACEHOLDER_SECRET.to_string());

    // 5b. The NTP time server the phone should sync its clock from. Phones on an isolated
    //     network have no Internet, so they need an internal source. Use the operator's
    //     configured `ntp_server` when set (a dedicated internal NTP appliance); otherwise
    //     default to the CommOS host itself (`media_ip`) so a freshly-provisioned handset shows
    //     the right time with no extra step — the host just needs an NTP service reachable there
    //     (e.g. chrony with `allow`).
    let ntp_server = st
        .ntp_server
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| registrar_host.clone());

    // 5c. The timezone the phone displays local time in. NTP only supplies UTC, so without this
    //     the clock reads UTC. Emitted only when the operator configured a `timezone`.
    let timezone = st.timezone.clone().filter(|s| !s.trim().is_empty());

    // 5d. Optional phone web-UI admin password — locks the handset down so a guest cannot open
    //     its web UI (factory admin/admin) and change SIP/network/dial settings. Re-asserted on
    //     every re-provision, so a checkout re-provision restores the locked state. Emitted only
    //     when the operator configured `phone_admin_password`.
    let admin_password = st
        .phone_admin_password
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    // 5e. Optional operator-supplied overlay: vendor-native `KEY = VALUE` lines from
    //     `{data_dir}/provision/<vendor>.cfg`, appended to the generated config (and overriding
    //     CommOS's own values on collision). The import hook for hardware-specific settings CommOS
    //     does not model — LCD backlight, screensaver, ringtones, … Missing file → empty → no-op.
    let overlay = load_overlay(&st.provision_dir, &vendor).await;

    // 5f. The phonebook, at the address the phone found us at, and the keys that show what others are
    //     doing. Before the operator's overlay, so that it can override them.
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).filter(|h| {
        !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".:-[]".contains(c))
    });
    let place = match &org {
        Some(o) => format!("provision/{}", o.slug),
        None => "provision".to_string(),
    };
    let https = asked_at.0.starts_with("https:");
    let at = st.secure_address().or_else(|| host.map(|h| format!("{}://{h}", if https { "https" } else { "http" })));
    let base = at.as_ref().map(|at| format!("{at}/{place}"));
    // Phones need not be told whom to believe about a certificate that is not from us.
    let by_us = !st.certificates.is_operators();
    let names = names(&st, tenant).await.unwrap_or_default();
    let keys = watch_keys(&account.watches, &names);
    if matches!(vendor.as_str(), "snom" | "fanvil") {
        let raw_overlay = overlay_file(&st.provision_dir, &vendor).await;
        let authority = st.certificates.authority_certificate().filter(|_| by_us);
        let phone = Phone {
            mac: &mac,
            file: &file,
            user_agent: user_agent.as_deref(),
            number: &account.number,
            name: &display_name,
            shown: &shown,
            secret: &secret,
            connect: &connect,
            ntp: &ntp_server,
            zone: timezone.as_deref(),
            admin_password,
            base: base.as_deref(),
            names: &names,
            keys: &keys,
            authority: authority.as_deref(),
            overlay: &overlay,
            raw_overlay: &raw_overlay,
        };
        tracing::info!(%mac, extension = %account.number, %vendor, ?user_agent, "provisioning: served");
        return match vendor.as_str() {
            "snom" => text_with(StatusCode::OK, "text/xml; charset=utf-8".into(), snom::render(&phone)),
            _ => text(StatusCode::OK, fanvil::render(&phone)),
        };
    }
    let mut settings = extras(&vendor, base.as_deref(), &keys);
    if vendor == "grandstream" && !keys.is_empty() {
        // What the phone calls itself, or what it was registered as.
        let model = [user_agent.as_deref(), device.as_ref().map(|d| d.model.as_str())].into_iter().flatten().find_map(grandstream_keys);
        match model {
            Some(has) => settings.extend(has.watching(&keys)),
            None => tracing::warn!(%mac, ?user_agent, "provisioning: this model has no keys that can show others, or is not known to us"),
        }
    }
    settings.extend(connect.settings(&vendor, at.as_deref().filter(|_| by_us)));
    settings.extend(on_screen(&vendor, &display_name, &shown));
    settings.extend(overlay);
    let overlay = last_of_each(settings);

    // 6. Render the vendor-specific config. Format, body, and Content-Type depend on the vendor
    //    and on the filename the phone asked for (Grandstream's `cfg<mac>.xml` wants XML).
    let (content_type, body) = render(
        &vendor,
        req.wants_xml,
        &mac,
        &account.number,
        &display_name,
        &secret,
        &registrar_host,
        registrar_port,
        &ntp_server,
        timezone.as_deref(),
        admin_password,
        &overlay,
    );
    tracing::info!(
        mac = %mac,
        extension = %account.number,
        vendor = %vendor,
        registrar = %registrar_host,
        wants_xml = req.wants_xml,
        user_agent = ?user_agent,
        "provisioning: served {vendor} config for {mac} → extension {}",
        account.number
    );
    text_with(StatusCode::OK, content_type, body)
}

/// Everybody phones may list: number and name.
async fn names(st: &AppState, tenant: Uuid) -> Result<Vec<(String, String)>, crate::store::StoreError> {
    let mut people = std::collections::HashMap::new();
    let mut cursor = None;
    loop {
        let page = st.store.list_devices(tenant, PAGE_SIZE, cursor).await?;
        for d in page.items {
            if let (Some(mac), Some(user)) = (d.mac.clone(), d.assigned_user_id) {
                people.insert(mac, user);
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = st.store.list_extensions(tenant, PAGE_SIZE, cursor).await?;
        for e in page.items.into_iter().filter(|e| !e.unlisted) {
            let name = match (e.listed_name(), e.phone_mac().and_then(|m| people.get(m))) {
                (Some(n), _) => n.to_string(),
                (None, Some(u)) => st.store.get_user(tenant, *u).await?.map(|u| u.display_name).unwrap_or_default(),
                _ => String::new(),
            };
            let name = if name.trim().is_empty() { format!("Extension {}", e.number) } else { name };
            out.push((e.number, name));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    out.sort_by_key(|(_, name)| name.to_lowercase());
    Ok(out)
}

/// `GET /provision/:organisation/:file`: the phonebook of somebody who shares this box.
pub async fn organisation_phonebook(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((slug, file)): Path<(String, String)>,
) -> Response {
    if !crate::api::peer::is_trusted_ip(&peer.ip()) {
        return text(StatusCode::FORBIDDEN, "provisioning is restricted to the local/private network\n".into());
    }
    let all = st.store.organisations().await.unwrap_or_default();
    match all.iter().find(|o| o.slug == slug) {
        Some(o) if file.ends_with("phonebook.xml") => phonebook(&st, o.base.id, file.starts_with("yealink-")).await,
        _ => text(StatusCode::NOT_FOUND, "no such file\n".into()),
    }
}

/// Whose phone this is: the extension, and the organisation if that is not the box's owner.
async fn find_owner(
    st: &AppState,
    mac: &str,
) -> Result<Option<(Option<Organisation>, Extension)>, crate::store::StoreError> {
    if let Some(e) = find_account(st, st.owner(), mac).await? {
        return Ok(Some((None, e)));
    }
    for o in st.store.organisations().await?.into_iter().filter(|o| o.base.id != st.owner()) {
        if let Some(e) = find_account(st, o.base.id, mac).await? {
            return Ok(Some((Some(o), e)));
        }
    }
    Ok(None)
}

/// The name an organisation's phones log in to. It need not exist in DNS, as they are told where to
/// send everything.
fn domain_for(o: &Organisation) -> String {
    crate::sip::server::domain_of(o).unwrap_or_else(|| format!("{}.commos.local", o.slug.to_ascii_lowercase()))
}

/// The same for a tenant; the box's owner's phones simply use its address.
pub(super) async fn domain_of(st: &AppState, tenant: Uuid) -> Result<Option<String>, crate::store::StoreError> {
    if tenant == st.owner() {
        return Ok(None);
    }
    Ok(st.store.organisations().await?.iter().find(|o| o.base.id == tenant).map(domain_for))
}

/// How a phone reaches us, where that is not plain UDP to our address.
struct Connect {
    domain: Option<String>,
    proxy: String,
    port: u16,
    tls_port: Option<u16>,
}

impl Connect {
    /// `issuer` is where a phone can fetch the certificate of who signed ours, such as `http://10.0.0.5:8080`.
    fn settings(&self, vendor: &str, issuer: Option<&str>) -> Vec<(String, String)> {
        let port = self.tls_port.unwrap_or(self.port);
        let mut out: Vec<(&str, String)> = Vec::new();
        match vendor {
            "yealink" => {
                if self.tls_port.is_some() {
                    out.push(("account.1.sip_server.1.transport_type", "2".into()));
                    out.push(("account.1.sip_server.1.port", port.to_string()));
                    // When the other side can.
                    out.push(("account.1.srtp_encryption", "1".into()));
                    out.extend(issuer.map(|at| ("static.trusted_certificates.url", format!("{at}/provision/authority.crt"))));
                }
                if let Some(d) = &self.domain {
                    out.push(("account.1.sip_server.1.address", d.clone()));
                    out.push(("account.1.outbound_proxy_enable", "1".into()));
                    out.push(("account.1.outbound_proxy.1.address", self.proxy.clone()));
                    out.push(("account.1.outbound_proxy.1.port", port.to_string()));
                }
            }
            "grandstream" => {
                if self.tls_port.is_some() {
                    out.push(("P130", "2".into()));
                    out.push(("P183", "1".into()));
                    out.push(("P47", format!("{}:{port}", self.proxy)));
                }
                if let Some(d) = &self.domain {
                    out.push(("P47", d.clone()));
                    out.push(("P48", format!("{}:{port}", self.proxy)));
                }
            }
            // The generic form is for a person to read.
            _ => out.extend(self.domain.iter().map(|d| ("domain", d.clone()))),
        }
        out.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }
}

/// Each setting once: the last that was said of it.
fn last_of_each(settings: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<_> = settings.into_iter().rev().filter(|(k, _)| seen.insert(k.clone())).collect();
    out.reverse();
    out
}

/// The setting for what the phone itself shows, where that is not the name it calls under.
fn on_screen(vendor: &str, name: &str, shown: &str) -> Option<(String, String)> {
    let key = match vendor {
        "yealink" => "account.1.label",
        "grandstream" => "P270",
        _ => return None,
    };
    // One line each.
    let shown: String = shown.chars().filter(|c| !c.is_control()).collect();
    (shown != name).then(|| (key.to_string(), shown))
}

async fn phonebook(st: &AppState, tenant: Uuid, yealink: bool) -> Response {
    match names(st, tenant).await {
        Ok(names) => text_with(StatusCode::OK, "text/xml; charset=utf-8".into(), phonebook_xml(&names, yealink)),
        Err(e) => {
            tracing::warn!(error = %e, "cannot make the phonebook");
            text(StatusCode::INTERNAL_SERVER_ERROR, "phonebook temporarily unavailable\n".into())
        }
    }
}

fn phonebook_xml(names: &[(String, String)], yealink: bool) -> String {
    let (root, entry): (_, fn(&str, &str) -> String) = match yealink {
        true => ("YealinkIPPhoneDirectory", |number, name| {
            format!("  <DirectoryEntry><Name>{name}</Name><Telephone>{number}</Telephone></DirectoryEntry>\n")
        }),
        false => ("AddressBook", |number, name| {
            format!(
                "  <Contact><LastName></LastName><FirstName>{name}</FirstName>\
                 <Phone><phonenumber>{number}</phonenumber><accountindex>1</accountindex></Phone></Contact>\n"
            )
        }),
    };
    let entries: String = names.iter().map(|(number, name)| entry(&xml_escape(number), &xml_escape(name))).collect();
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<{root}>\n{entries}</{root}>\n")
}

/// The keys that show what others are doing: the number each watches, and what to write on it.
fn watch_keys(watches: &[String], names: &[(String, String)]) -> Vec<(String, String)> {
    let label = |n: &String| {
        let name = names.iter().find(|(x, _)| x == n).map(|(_, name)| name.clone());
        name.or_else(|| crate::control::parking::place(n).flatten().map(|p| format!("Park {p}"))).unwrap_or_else(|| n.clone())
    };
    watches.iter().map(|n| (n.clone(), label(n))).collect()
}

/// The keys a Grandstream model has, from the configuration templates Grandstream publishes for each.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GrandstreamKeys {
    /// Physical keys beside the screen ("multi-purpose keys").
    physical: u32,
    /// Keys at the screen: how many are there from the start, and how many with the ones that can be added
    /// on further pages. The first is the phone's own line.
    fixed: u32,
    screen: u32,
    /// The GXP21xx have another code for "busy lamp" on the first kind than on all others.
    old_codes: bool,
}

/// What `model` has, from its name or anything that mentions it, such as a User-Agent.
fn grandstream_keys(model: &str) -> Option<GrandstreamKeys> {
    const MODELS: &[(&str, u32, u32, u32)] = &[
        ("GXP1628", 8, 0, 0),
        ("GXP1630", 8, 0, 0),
        ("GXP2130", 8, 3, 12),
        ("GXP2135", 0, 8, 32),
        ("GXP2140", 0, 4, 16),
        ("GXP2160", 24, 6, 24),
        ("GXP2170", 0, 12, 48),
        ("GRP2602", 0, 4, 8),
        ("GRP2603", 0, 6, 12),
        ("GRP2604", 10, 6, 12),
        ("GRP2612", 0, 4, 16),
        ("GRP2613", 0, 6, 24),
        ("GRP2614", 24, 4, 16),
        ("GRP2615", 0, 10, 40),
        ("GRP2616", 24, 6, 24),
        ("GRP2624", 0, 8, 32),
        ("GRP2634", 10, 8, 32),
        ("GRP2636", 24, 12, 48),
        ("GRP2650", 0, 14, 56),
        ("GRP2670", 0, 12, 48),
    ];
    let model = model.to_ascii_uppercase();
    let (name, physical, fixed, screen) = MODELS.iter().find(|(name, ..)| model.contains(name))?;
    Some(GrandstreamKeys { physical: *physical, fixed: *fixed, screen: *screen, old_codes: name.starts_with("GXP21") })
}

impl GrandstreamKeys {
    /// Settings that make keys watch these numbers: the physical ones first. Other keys are left as they are,
    /// as somebody may have set them on the phone.
    fn watching(&self, keys: &[(String, String)]) -> Vec<(String, String)> {
        let physical = (1..=self.physical).map(|n| (physical_key(n), "1"));
        let screen = (2..=self.screen.min(24)).map(|n| (screen_key(n), if self.old_codes && n <= self.fixed { "11" } else { "1" }));
        let places = physical.chain(screen);
        keys.iter()
            .zip(places)
            .flat_map(|((number, label), (p, busy_lamp))| {
                // Its kind, account (0 is the first), label and number.
                let values = [busy_lamp, "0", label, number].map(str::to_string);
                p.into_iter().map(|p| format!("P{p}")).zip(values).collect::<Vec<_>>()
            })
            .collect()
    }
}

/// The P-values of a physical key: kind, account, label, number.
fn physical_key(n: u32) -> [u32; 4] {
    let four = |first| [first, first + 1, first + 2, first + 3];
    match n {
        1..=7 => [322 + n, 298 + 3 * n, 299 + 3 * n, 300 + 3 * n],
        8 => four(353),
        9..=18 => four(357 + 4 * (n - 9)),
        _ => four(1440 + 4 * (n - 19)),
    }
}

/// The same of a key at the screen, of which we know the first 24.
fn screen_key(n: u32) -> [u32; 4] {
    match n {
        1..=6 => [1361 + 2 * n, 1362 + 2 * n, 1463 + 2 * n, 1464 + 2 * n],
        _ => std::array::from_fn(|i| 23800 + 4 * (n - 7) + i as u32),
    }
}

/// Vendor settings for the phonebook and for keys that watch other numbers.
/// `base` is where the phonebook is, such as `10.0.0.5:8080/provision`.
fn extras(vendor: &str, base: Option<&str>, keys: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut set = |k: &str, v: &str| out.push((k.to_string(), v.to_string()));
    match vendor {
        "yealink" => {
            if let Some(base) = base {
                set("remote_phonebook.data.1.url", &format!("{base}/yealink-phonebook.xml"));
                set("remote_phonebook.data.1.name", "Directory");
            }
            set("account.1.direct_pickup_code", "**");
            set("account.1.group_pickup_code", "*8");
            // The first key is the phone's own line.
            for (i, (number, label)) in keys.iter().enumerate() {
                let key = format!("linekey.{}", i + 2);
                set(&format!("{key}.type"), "16");
                set(&format!("{key}.line"), "1");
                set(&format!("{key}.value"), number);
                set(&format!("{key}.label"), label);
                set(&format!("{key}.pickup_value"), "**");
            }
        }
        "grandstream" => {
            if let Some(base) = base {
                // Fetched over HTTP (1) or HTTPS (3), as `phonebook.xml` under this path, and again every 12 hours.
                let (how, path) = match base.strip_prefix("https://") {
                    Some(path) => ("3", path),
                    None => ("1", base.trim_start_matches("http://")),
                };
                set("P330", how);
                set("P331", path);
                set("P332", "720");
            }
        }
        _ => {}
    }
    out
}

/// Scan the tenant's devices for the one whose `mac == mac`.
///
/// Devices are paged; we stop at the first MAC match. Returns `Ok(None)` when no device
/// carries this MAC (the binding may exist only on the Extension). Store errors are
/// propagated so the caller can decide (here: fall back to generic).
async fn find_device(
    st: &AppState,
    tenant: Uuid,
    mac: &str,
) -> Result<Option<Device>, crate::store::StoreError> {
    let mut cursor: Option<String> = None;
    loop {
        let page: crate::store::Page<Device> =
            st.store.list_devices(tenant, PAGE_SIZE, cursor).await?;
        if let Some(dev) = page
            .items
            .into_iter()
            .find(|d| d.mac.as_deref() == Some(mac))
        {
            return Ok(Some(dev));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
}

/// The human display name for the phone's LCD. Prefers the assigned person's name (set during
/// onboarding from the operator's choice); falls back to `Ext <number>`. A missing user or store
/// error is non-fatal — the phone still provisions with the default name.
async fn resolve_display_name(
    st: &AppState,
    tenant: Uuid,
    device: Option<&Device>,
    ext_number: &str,
) -> String {
    let fallback = || format!("Ext {ext_number}");
    let Some(user_id) = device.and_then(|d| d.assigned_user_id) else {
        return fallback();
    };
    match st.store.get_user(tenant, user_id).await {
        Ok(Some(u)) if !u.display_name.trim().is_empty() => u.display_name,
        Ok(_) => fallback(),
        Err(e) => {
            tracing::warn!(error = %e, mac_user = %user_id, "display-name lookup failed; using default");
            fallback()
        }
    }
}

/// Scan the tenant's extensions for the one bound to `mac` (its `label`).
///
/// Extensions are paged; we stop at the first match. Returns `Ok(None)` if no extension
/// carries this MAC. Any store error is propagated so the caller can answer 500.
async fn find_account(
    st: &AppState,
    tenant: Uuid,
    mac: &str,
) -> Result<Option<Extension>, crate::store::StoreError> {
    let mut cursor: Option<String> = None;
    loop {
        let page = st.store.list_extensions(tenant, PAGE_SIZE, cursor).await?;
        if let Some(ext) = page
            .items
            .into_iter()
            .find(|e| e.phone_mac() == Some(mac))
        {
            return Ok(Some(ext));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
}

/// Load an operator-supplied overlay for `vendor` from `{provision_dir}/<vendor>.cfg`.
///
/// The file is a set of vendor-native `KEY = VALUE` lines (Grandstream P-codes, Yealink dotted
/// keys) — the import hook for hardware-specific settings CommOS does not model. Absent or
/// unreadable file → empty (a no-op): the overlay is optional and never fails a provisioning
/// request. Parsing is delegated to [`parse_overlay`].
async fn load_overlay(provision_dir: &str, vendor: &str) -> Vec<(String, String)> {
    parse_overlay(&overlay_file(provision_dir, vendor).await)
}

/// The overlay as it was written; empty if there is none, which is the common case.
async fn overlay_file(provision_dir: &str, vendor: &str) -> String {
    tokio::fs::read_to_string(format!("{}/{vendor}.cfg", provision_dir.trim_end_matches('/'))).await.unwrap_or_default()
}

/// Parse an overlay file body into `(key, value)` pairs.
///
/// One `KEY = VALUE` (or `KEY=VALUE`) per line; blank lines and `#`/`;` comment lines are
/// ignored. The value is the remainder after the first `=`, trimmed (so values may contain `=`).
/// Keys are restricted to a simple token (`A–Z a–z 0–9 _ . -`) so a stray line can never break the
/// Grandstream XML document it may be injected into; malformed lines are skipped, not fatal.
fn parse_overlay(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
        {
            continue;
        }
        out.push((key.to_string(), value.to_string()));
    }
    out
}

/// Render a provisioning config for `vendor`, returning `(content_type, body)`.
///
/// Data-driven: the `match` on `vendor` (a lowercase `Device.vendor_key`) selects the format.
/// Known vendors get their native shape; `polycom`, `unknown`, and anything unrecognised fall
/// through to the generic vendor-neutral INI block. `wants_xml` (set when the phone asked for a
/// `.xml` file) picks Grandstream's XML document over its plain-text P-value form; `mac` is
/// embedded in that XML's `<mac>` element so the handset can validate it.
///
/// The return carries the Content-Type so each vendor form is served as the phone expects —
/// plain text for the P-value / INI shapes, `text/xml` for the Grandstream XML document.
///
/// The SIP password is the real per-device secret resolved at delivery (`CHANGEME` placeholder
/// only when none was minted); `ntp_server` is the time source the phone syncs its clock from,
/// `timezone` (when `Some`) is the POSIX TZ the phone displays local time in, and `admin_password`
/// (when `Some`) is the handset web-UI password used to lock the phone down against tampering.
/// Every form also points the Message/voicemail key at the [`VOICEMAIL_ACCESS_CODE`]. Finally,
/// `overlay` is the operator-supplied vendor-native `(key, value)` pairs appended last (so they
/// override CommOS's own values on collision) — the import hook for hardware-specific settings.
#[allow(clippy::too_many_arguments)]
fn render(
    vendor: &str,
    wants_xml: bool,
    mac: &str,
    ext_number: &str,
    display_name: &str,
    secret: &str,
    registrar: &str,
    port: u16,
    ntp_server: &str,
    timezone: Option<&str>,
    admin_password: Option<&str>,
    overlay: &[(String, String)],
) -> (String, String) {
    let plain = "text/plain; charset=utf-8".to_string();
    match vendor {
        "yealink" => (plain, render_yealink(ext_number, display_name, secret, registrar, port, ntp_server, timezone, admin_password, overlay)),
        // Grandstream fetches `cfg<mac>.xml` (XML) and `cfg<mac>` (plain-text P-values); serve the
        // shape it asked for so both the modern (XML) and legacy (plain P-value) paths register.
        "grandstream" if wants_xml => (
            "text/xml; charset=utf-8".to_string(),
            render_grandstream_xml(mac, ext_number, display_name, secret, registrar, port, ntp_server, timezone, admin_password, overlay),
        ),
        "grandstream" => (
            plain,
            render_grandstream(ext_number, display_name, secret, registrar, port, ntp_server, timezone, admin_password, overlay),
        ),
        // polycom / unknown / no device / anything else → generic fallback. The generic INI has
        // no portable web-UI-password key, so `admin_password` is intentionally not emitted here.
        _ => (plain, render_generic(ext_number, display_name, secret, registrar, port, ntp_server, timezone, overlay)),
    }
}

/// Yealink-style `.cfg` (`account.1.*` dotted keys). Yealink phones consume this format
/// directly. `account.1.label` / `display_name` are what the handset shows on its LCD.
/// `local_time.ntp_server1` points the phone's clock at the internal time source; when a
/// timezone is configured, `local_time.time_zone_name` sets the displayed local time (Yealink
/// also honours the Olson/POSIX name here). `voice_mail.number.1` is what the handset's Message
/// key dials — the `*97` retrieval code. When an admin password is configured,
/// `static.security.user_password = admin:<pw>` locks the phone's web UI against tampering.
/// Signature line: `account.1.sip_server.1.address`.
#[allow(clippy::too_many_arguments)]
fn render_yealink(ext_number: &str, display_name: &str, secret: &str, registrar: &str, port: u16, ntp_server: &str, timezone: Option<&str>, admin_password: Option<&str>, overlay: &[(String, String)]) -> String {
    let mut out = format!(
        "#!version:1.0.0.1\n\
         # CommOS auto-provisioning config (Yealink)\n\
         account.1.enable = 1\n\
         account.1.label = {display_name}\n\
         account.1.display_name = {display_name}\n\
         account.1.user_name = {number}\n\
         account.1.auth_name = {number}\n\
         account.1.password = {secret}\n\
         account.1.sip_server.1.address = {registrar}\n\
         account.1.sip_server.1.port = {port}\n\
         account.1.sip_server.1.transport_type = 0\n\
         account.1.sip_server.1.expires = 3600\n\
         # The Message key dials the voicemail retrieval code.\n\
         voice_mail.number.1 = {vm}\n\
         # Honour an unsolicited check-sync NOTIFY so CommOS can reboot/re-provision the phone\n\
         # remotely (onboarding + guest check-in/checkout).\n\
         sip.notify_reboot_enable = 1\n\
         # Sync the clock from the internal NTP source.\n\
         local_time.ntp_server1 = {ntp}\n",
        number = ext_number,
        display_name = display_name,
        secret = secret,
        registrar = registrar,
        port = port,
        vm = VOICEMAIL_ACCESS_CODE,
        ntp = ntp_server,
    );
    if let Some(tz) = timezone {
        out.push_str(&format!("# Display local time in the configured timezone.\nlocal_time.time_zone_name = {tz}\n"));
    }
    if let Some(pw) = admin_password {
        out.push_str(&format!("# Lock the phone's web UI so guests cannot change its settings.\nstatic.security.user_password = admin:{pw}\n"));
    }
    if !overlay.is_empty() {
        let said_again = |line: &str| line.split_once(" = ").is_some_and(|(k, _)| overlay.iter().any(|(o, _)| o == k));
        out = out.lines().filter(|l| !said_again(l)).map(|l| format!("{l}\n")).collect();
        out.push_str("# Operator-supplied hardware settings (provision/yealink.cfg).\n");
        for (key, value) in overlay {
            out.push_str(&format!("{key} = {value}\n"));
        }
    }
    out
}

/// The account-1 (plus time-server) P-values a GXP/GRP/DP/HT handset provisions from, shared by
/// the plain-text and XML Grandstream renderers so the two forms can never drift. The P-codes are
/// stable across the current GXP/GRP families: `P271` account active, `P270` account name (LCD
/// label), `P3` display name (caller-ID), `P35` SIP User ID, `P36` Authenticate ID, `P34`
/// Authenticate Password, `P47` SIP Server (a non-default server port rides here as `host:port` —
/// there is no separate per-account server-port code; `P40` is the phone's own local SIP port),
/// `P130` SIP transport (`0` = UDP), `P32` register expiration in **minutes**, `P33` the account
/// Voice Mail access number (what the Message key dials — the `*97` retrieval code), `P30` the NTP
/// time server (so the phone picks its clock up from the internal source), and `P1409` = `0` to
/// disable the phone's TR-069/CWMP client. CommOS provisions over plain HTTP, not TR-069, so an
/// enabled client just spams "CPE connection failed" trying to reach an ACS that isn't there;
/// forcing it off clears that warning zero-touch. When a timezone is configured, `P64` sets the
/// self-defined timezone (POSIX TZ) so the phone shows local time; when an admin password is
/// configured, `P2` sets the web-UI admin password to lock the phone down against tampering.
#[allow(clippy::too_many_arguments)]
fn grandstream_pvalues(
    ext_number: &str,
    display_name: &str,
    secret: &str,
    registrar: &str,
    port: u16,
    ntp_server: &str,
    timezone: Option<&str>,
    admin_password: Option<&str>,
) -> Vec<(&'static str, String)> {
    let sip_server = if port == 5060 { registrar.to_string() } else { format!("{registrar}:{port}") };
    let mut pvalues = vec![
        ("P271", "1".to_string()),
        ("P270", display_name.to_string()),
        ("P3", display_name.to_string()),
        ("P35", ext_number.to_string()),
        ("P36", ext_number.to_string()),
        ("P34", secret.to_string()),
        ("P47", sip_server),
        ("P130", "0".to_string()),
        ("P32", "60".to_string()),
        // Message key → voicemail retrieval code.
        ("P33", VOICEMAIL_ACCESS_CODE.to_string()),
        ("P30", ntp_server.to_string()),
        // Disable TR-069/CWMP: CommOS isn't an ACS, so an enabled client only logs
        // "CPE connection failed". Off = no warning.
        ("P1409", "0".to_string()),
    ];
    if let Some(tz) = timezone {
        pvalues.push(("P64", tz.to_string()));
    }
    if let Some(pw) = admin_password {
        pvalues.push(("P2", pw.to_string()));
    }
    pvalues
}

/// Grandstream **plain-text P-value file** — `Pxxx = value` lines with `#` comments, the form a
/// handset consumes from the no-extension `cfg<mac>` (and `cfg<mac>.cfg`) request. Signature line:
/// `P47 = <registrar>`.
#[allow(clippy::too_many_arguments)]
fn render_grandstream(ext_number: &str, display_name: &str, secret: &str, registrar: &str, port: u16, ntp_server: &str, timezone: Option<&str>, admin_password: Option<&str>, overlay: &[(String, String)]) -> String {
    let mut out = String::from("# CommOS auto-provisioning config (Grandstream, plain-text P-values)\n");
    for (code, value) in grandstream_pvalues(ext_number, display_name, secret, registrar, port, ntp_server, timezone, admin_password).into_iter().filter(|(c, _)| !overlay.iter().any(|(o, _)| o == c)) {
        out.push_str(&format!("{code} = {value}\n"));
    }
    if !overlay.is_empty() {
        out.push_str("# Operator-supplied hardware settings (provision/grandstream.cfg).\n");
        for (code, value) in overlay {
            out.push_str(&format!("{code} = {value}\n"));
        }
    }
    out
}

/// Grandstream **XML config document** — the `<gs_provision>` form newer GXP/GRP firmware fetches
/// as `cfg<mac>.xml`. Same P-values as the plain-text form, wrapped per Grandstream's XML
/// provisioning schema. The `<mac>` element lets the handset validate the file is meant for it;
/// values are XML-escaped. Signature line: `<P47>`.
#[allow(clippy::too_many_arguments)]
fn render_grandstream_xml(mac: &str, ext_number: &str, display_name: &str, secret: &str, registrar: &str, port: u16, ntp_server: &str, timezone: Option<&str>, admin_password: Option<&str>, overlay: &[(String, String)]) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n");
    out.push_str("<!-- CommOS auto-provisioning config (Grandstream XML) -->\n");
    out.push_str("<gs_provision version=\"1\">\n");
    out.push_str(&format!("  <mac>{}</mac>\n", xml_escape(mac)));
    out.push_str("  <config version=\"1\">\n");
    for (code, value) in grandstream_pvalues(ext_number, display_name, secret, registrar, port, ntp_server, timezone, admin_password).into_iter().filter(|(c, _)| !overlay.iter().any(|(o, _)| o == c)) {
        out.push_str(&format!("    <{code}>{}</{code}>\n", xml_escape(&value)));
    }
    // Operator overlay (provision/grandstream.cfg): the same `Pxxx = value` pairs, wrapped as XML
    // elements so the hardware-specific settings apply to the XML provisioning path too. Keys are
    // token-validated in `parse_overlay`, so they are safe as element names; values are escaped.
    for (code, value) in overlay {
        out.push_str(&format!("    <{code}>{}</{code}>\n", xml_escape(value)));
    }
    out.push_str("  </config>\n");
    out.push_str("</gs_provision>\n");
    out
}

/// Minimal XML text escaping for P-value content (display names, secrets) placed between tags.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The original generic, vendor-neutral INI block — the fallback for polycom / unknown / no
/// device. INI-style `key=value` with `#` comments, a shape most phones and config converters
/// accept. Signature line: `[account]`.
#[allow(clippy::too_many_arguments)]
fn render_generic(ext_number: &str, display_name: &str, secret: &str, registrar_host: &str, registrar_port: u16, ntp_server: &str, timezone: Option<&str>, overlay: &[(String, String)]) -> String {
    let timezone_line = match timezone {
        Some(tz) => format!("# Local timezone (POSIX TZ) so the displayed clock is not UTC.\ntimezone={tz}\n"),
        None => String::new(),
    };
    let mut out = format!(
        "# CommOS auto-provisioning config\n\
         # Generic, vendor-neutral form. Vendor-specific formats (Yealink/Grandstream) are\n\
         # served when the bound Device's vendor_key is known; a converter can map these keys.\n\
         \n\
         [account]\n\
         # SIP username / auth identity — the Extension number bound to this device.\n\
         username={number}\n\
         auth_user={number}\n\
         password={secret}\n\
         display_name={display_name}\n\
         # Number the phone's Message/voicemail key dials — the *97 retrieval code.\n\
         voicemail_number={vm}\n\
         \n\
         [sip]\n\
         # Registrar / outbound proxy the phone REGISTERs against.\n\
         registrar={registrar_host}\n\
         port={registrar_port}\n\
         transport=UDP\n\
         # Re-registration interval (seconds).\n\
         register_expiry=3600\n\
         enabled=1\n\
         \n\
         [time]\n\
         # NTP time source — the internal server, so the phone's clock is correct.\n\
         ntp_server={ntp}\n\
         {timezone_line}",
        number = ext_number,
        secret = secret,
        display_name = display_name,
        vm = VOICEMAIL_ACCESS_CODE,
        registrar_host = registrar_host,
        registrar_port = registrar_port,
        ntp = ntp_server,
        timezone_line = timezone_line,
    );
    if !overlay.is_empty() {
        out.push_str("\n[custom]\n# Operator-supplied hardware settings (provision/<vendor>.cfg).\n");
        for (key, value) in overlay {
            out.push_str(&format!("{key}={value}\n"));
        }
    }
    out
}

/// Build a `text/plain; charset=utf-8` response. Used for all error paths.
fn text(status: StatusCode, body: String) -> Response {
    text_with(status, "text/plain; charset=utf-8".to_string(), body)
}

/// Build a response with an explicit Content-Type. A real deployment negotiates vendor MIME
/// types here; the reference form is always plain text.
fn text_with(status: StatusCode, content_type: String, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, content_type)],
        body,
    )
        .into_response()
}

/// Best-effort vendor detection from a phone's HTTP `User-Agent`. Desk phones fetch their config
/// with a vendor-identifying UA (e.g. `Grandstream GXP2170 1.0.11.34`, `Yealink SIP-T46S …`), so
/// this recovers the vendor when the OUI wasn't recognised at onboarding. Returns a lowercase
/// `vendor_key` matching what [`render`] dispatches on, or `None` when unrecognised.
fn vendor_from_user_agent(ua: &str) -> Option<&'static str> {
    let ua = ua.to_ascii_lowercase();
    if ua.contains("yealink") {
        Some("yealink")
    } else if ua.contains("grandstream") {
        Some("grandstream")
    } else if ua.contains("fanvil") {
        Some("fanvil")
    } else if ua.contains("snom") {
        Some("snom")
    } else if ua.contains("polycom") || ua.contains("poly") {
        Some("polycom")
    } else {
        None
    }
}

/// A parsed provisioning request: the device MAC and whether the phone asked for the XML form.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProvisionRequest {
    /// The MAC, normalised to 12 lowercase hex chars, no separators.
    mac: String,
    /// True when the requested filename ended in `.xml` (Grandstream's XML config form).
    wants_xml: bool,
    /// True when only a Snom phone asks for such a name.
    of_snom: bool,
}

/// Parse a provisioning filename into the MAC it addresses and the format the phone wants.
///
/// Phones name their own config file, so we accept every shape they ask for:
///   * `<mac>.cfg` / bare `<mac>` — Yealink and the generic convention,
///   * `cfg<mac>` / `cfg<mac>.cfg` / `cfg<mac>.xml` — Grandstream (it prefixes `cfg` and, on
///     newer firmware, appends `.xml`),
///   * `snomD345-<MAC>.htm` — Snom.
///
/// The MAC may carry `:`/`-`/`.` separators and any case. A trailing `.xml` selects the XML form;
/// the leading `cfg` is Grandstream's prefix — and since a valid 12-hex MAC can never begin with
/// the literal `cfg` (`g` is not a hex digit), stripping it is unambiguous. Returns `None` for
/// anything that is not a MAC (so the handler can 404).
fn parse_provision_target(s: &str) -> Option<ProvisionRequest> {
    let lower = s.to_ascii_lowercase();
    let wants_xml = lower.ends_with(".xml");
    // Strip a trailing extension the phone appends (`.xml` or `.cfg`).
    let stem = lower
        .strip_suffix(".xml")
        .or_else(|| lower.strip_suffix(".cfg"))
        .or_else(|| lower.strip_suffix(".htm"))
        .unwrap_or(&lower);
    // Strip Grandstream's leading `cfg` prefix when present (unambiguous: `g` is not hex).
    let stem = stem.strip_prefix("cfg").unwrap_or(stem);
    let of_snom = stem.starts_with("snom");
    let stem = if of_snom { stem.rsplit_once('-')?.1 } else { stem };
    // Remove the accepted MAC separators.
    let cleaned: String = stem
        .chars()
        .filter(|c| *c != ':' && *c != '-' && *c != '.')
        .collect();
    // Must be exactly 12 hex digits.
    if cleaned.len() == 12 && cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(ProvisionRequest { mac: cleaned, wants_xml, of_snom })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_get_a_phonebook_and_watching_keys() {
        let names = [("201".to_string(), "Bo & Co <x>".to_string())];
        let book = phonebook_xml(&names, true);
        assert!(book.contains("<Name>Bo &amp; Co &lt;x&gt;</Name><Telephone>201</Telephone>"));
        assert!(phonebook_xml(&names, false).contains("<phonenumber>201</phonenumber>"));
        let y = extras("yealink", Some("http://10.0.0.6:8080/provision"), &watch_keys(&["201".into(), "*701".into()], &names));
        let has = |k: &str, v: &str| y.iter().any(|(a, b)| a == k && b == v);
        assert!(has("linekey.2.value", "201") && has("linekey.3.label", "Park 1"));
        assert!(has("remote_phonebook.data.1.url", "http://10.0.0.6:8080/provision/yealink-phonebook.xml"));
        let g = extras("grandstream", Some("http://10.0.0.6:8080/provision"), &[]);
        assert_eq!(g[0], ("P330".to_string(), "1".to_string()));
        assert_eq!(g[1], ("P331".to_string(), "10.0.0.6:8080/provision".to_string()));
        let g = extras("grandstream", Some("https://pbx.example.com:8443/provision"), &[]);
        assert_eq!(g[0], ("P330".to_string(), "3".to_string()));
        assert_eq!(g[1], ("P331".to_string(), "pbx.example.com:8443/provision".to_string()));
    }

    #[test]
    fn grandstream_keys_watch_others() {
        // As in Grandstream's templates, first and last of each run of numbers.
        assert_eq!([1, 7, 8, 9, 18, 19, 24].map(physical_key), [
            [323, 301, 302, 303],
            [329, 319, 320, 321],
            [353, 354, 355, 356],
            [357, 358, 359, 360],
            [393, 394, 395, 396],
            [1440, 1441, 1442, 1443],
            [1460, 1461, 1462, 1463],
        ]);
        assert_eq!([1, 6, 7, 24].map(screen_key), [
            [1363, 1364, 1465, 1466],
            [1373, 1374, 1475, 1476],
            [23800, 23801, 23802, 23803],
            [23868, 23869, 23870, 23871],
        ]);
        let keys: Vec<_> = (201..240).map(|n| (n.to_string(), format!("Phone {n}"))).collect();
        let on = |ua: &str| grandstream_keys(ua).unwrap().watching(&keys);
        let has = |all: &[(String, String)], p: &str, v: &str| all.iter().any(|(a, b)| a == p && b == v);
        // The same key has another code when it is one of the first.
        assert!(has(&on("Grandstream Model HW GXP2140 SW 1.0.11.79"), "P1369", "11"));
        assert!(has(&on("Grandstream GXP2170 1.0.11.79"), "P1365", "11"));
        assert!(has(&on("gxp2140"), "P1371", "1"));
        assert!(has(&on("Grandstream GRP2612 1.0.13.127"), "P1369", "1"));
        // Physical keys come first, then those at the screen, but never the phone's own line.
        let both = on("Grandstream GXP2130 1.0.11.79");
        assert!(has(&both, "P303", "201") && has(&both, "P356", "208") && has(&both, "P1468", "209"));
        assert!(has(&both, "P1365", "11") && has(&both, "P1369", "1"));
        assert_eq!(both.len(), 4 * (8 + 11));
        assert!(!both.iter().any(|(p, _)| p == "P1363"));
        assert_eq!(grandstream_keys("Grandstream GXP1625 1.0.7.70"), None); // has no such keys
    }

    #[test]
    fn phones_are_told_how_to_connect() {
        let plain = Connect { domain: None, proxy: "10.0.0.6".into(), port: 5060, tls_port: None };
        assert!(plain.settings("yealink", None).is_empty() && plain.settings("grandstream", None).is_empty());
        let c = Connect { domain: Some("acme.example".into()), tls_port: Some(5061), ..plain };
        let has = |vendor, k: &str, v: &str| {
            let all = c.settings(vendor, Some("http://10.0.0.6:8080"));
            all.iter().rev().find(|(a, _)| a == k).is_some_and(|(_, b)| b == v)
        };
        assert!(has("yealink", "account.1.sip_server.1.address", "acme.example"));
        assert!(has("yealink", "account.1.outbound_proxy.1.address", "10.0.0.6"));
        assert!(has("yealink", "account.1.sip_server.1.transport_type", "2"));
        assert!(has("yealink", "static.trusted_certificates.url", "http://10.0.0.6:8080/provision/authority.crt"));
        assert!(has("grandstream", "P47", "acme.example") && has("grandstream", "P48", "10.0.0.6:5061"));
        // Each setting is said once, so that it is not up to the phone which one counts.
        let xml = render_grandstream_xml("000b82a1b2c3", "101", "Ann", "s", "10.0.0.6", 5060, "10.0.0.6", None, None, &last_of_each(c.settings("grandstream", None)));
        assert!(xml.contains("<P130>2</P130>") && xml.contains("<P47>acme.example</P47>"));
        assert_eq!((xml.matches("<P130>").count(), xml.matches("<P47>").count()), (1, 1));
    }

    /// Everything a Snom or Fanvil phone could be told, but for what `change` does to it.
    fn told(change: impl FnOnce(&mut Phone), render: fn(&Phone) -> String) -> String {
        let connect = Connect { domain: None, proxy: "10.0.0.6".into(), port: 5060, tls_port: None };
        let pairs = |all: &[(&str, &str)]| all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let names = pairs(&[("201", "Bo & \"Co\""), ("202", "Ann")]);
        let keys = pairs(&[("201", "Bo & \"Co\""), ("*701", "Park 1")]);
        let mut phone = Phone {
            mac: "000413a11fa7",
            file: "snomD345-000413A11FA7.htm",
            user_agent: None,
            number: "202",
            name: "Ann",
            shown: "Welcome, Ann",
            secret: "s3<cr3t",
            connect: &connect,
            ntp: "10.0.0.9",
            zone: Some("Europe/Berlin"),
            admin_password: None,
            base: Some("http://10.0.0.6:8080/provision"),
            names: &names,
            keys: &keys,
            authority: Some("-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n"),
            overlay: &[],
            raw_overlay: "",
        };
        change(&mut phone);
        render(&phone)
    }

    #[test]
    fn a_snom_gets_its_settings() {
        assert_eq!(
            told(|_| (), snom::render),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<settings>\n<phone-settings>\n\
             <user_active idx=\"1\" perm=\"\">on</user_active>\n\
             <user_realname idx=\"1\" perm=\"\">Ann</user_realname>\n\
             <user_idle_text idx=\"1\" perm=\"\">Welcome, Ann</user_idle_text>\n\
             <user_name idx=\"1\" perm=\"\">202</user_name>\n\
             <user_pname idx=\"1\" perm=\"\">202</user_pname>\n\
             <user_pass idx=\"1\" perm=\"\">s3&lt;cr3t</user_pass>\n\
             <user_host idx=\"1\" perm=\"\">10.0.0.6</user_host>\n\
             <user_outbound idx=\"1\" perm=\"\"></user_outbound>\n\
             <user_srtp idx=\"1\" perm=\"\">off</user_srtp>\n\
             <user_savp idx=\"1\" perm=\"\">off</user_savp>\n\
             <user_auth_tag idx=\"1\" perm=\"\">off</user_auth_tag>\n\
             <user_expiry idx=\"1\" perm=\"\">3600</user_expiry>\n\
             <user_mailbox idx=\"1\" perm=\"\">202</user_mailbox>\n\
             <user_mailbox_retrieve idx=\"1\" perm=\"\">*97</user_mailbox_retrieve>\n\
             <ntp_server perm=\"\">10.0.0.9</ntp_server>\n\
             <timezone perm=\"\">GER+1</timezone>\n\
             </phone-settings>\n\
             <functionKeys e=\"2\">\n\
             <fkey idx=\"1\" context=\"active\" label=\"Bo &amp; &quot;Co&quot;\" perm=\"\">blf sip:201@10.0.0.6;user=phone</fkey>\n\
             <fkey idx=\"2\" context=\"active\" label=\"Park 1\" perm=\"\">blf sip:*701@10.0.0.6;user=phone</fkey>\n\
             </functionKeys>\n\
             <tbook e=\"2\">\n\
             <item context=\"active\" type=\"\"><name>Bo &amp; &quot;Co&quot;</name><number>201</number><number_type>sip</number_type></item>\n\
             </tbook>\n\
             </settings>\n"
        );
    }

    #[test]
    fn a_snom_is_told_about_encryption_locks_and_what_the_operator_wants() {
        let connect: &'static _ = Box::leak(Box::new(Connect { domain: Some("acme.example".into()), proxy: "10.0.0.6".into(), port: 5060, tls_port: Some(5061) }));
        let overlay: &'static [_] = [("timezone", "USA-5"), ("language", "Deutsch")].map(|(k, v)| (k.to_string(), v.to_string())).to_vec().leak();
        let all = told(|p| (p.connect, p.admin_password, p.overlay) = (connect, Some("pw"), overlay), snom::render);
        let has = |line: &str| assert!(all.contains(line), "{line}\n{all}");
        has(">acme.example</user_host>");
        has(">10.0.0.6:5061;transport=tls</user_outbound>");
        has(">mandatory</user_savp>");
        has("<certificate type=\"base64\">\nQUJD\n</certificate>");
        has("<http_pass perm=\"\">pw</http_pass>");
        has("<admin_mode perm=\"\">off</admin_mode>");
        has("<timezone perm=\"\">USA-5</timezone>");
        has("<language perm=\"\">Deutsch</language>");
        assert!(!all.contains("GER+1"));
        // Another make of web page, few keys, or a model we have never heard of.
        let d8 = told(|p| (p.file, p.admin_password) = ("snomD865-000413A11FA7.htm", Some("pw")), snom::render);
        assert!(d8.contains("<webserver_admin_password") && !d8.contains("<http_pass"));
        let d120 = told(|p| p.file = "snomD120-000413A11FA7.htm", snom::render);
        assert!(d120.contains("idx=\"1\" context") && !d120.contains("idx=\"2\" context"));
        assert!(!told(|p| p.file = "snomX9-000413A11FA7.htm", snom::render).contains("<fkey"));
    }

    #[test]
    fn a_fanvil_gets_its_settings() {
        let first = format!("<<VOIP CONFIG FILE>>Version:2.0002{}\r\n", " ".repeat(28));
        assert_eq!(first.len(), 64);
        let expected = first
            + "<GLOBAL CONFIG MODULE>\r\n\
               SNTP Server        :10.0.0.9\r\n\
               Enable SNTP        :1\r\n\
               Time Zone          :4\r\n\
               Location           :11\r\n\
               <SIP CONFIG MODULE>\r\n\
               SIP1 Phone Number  :202\r\n\
               SIP1 Display Name  :Ann\r\n\
               SIP1 Sip Name      :10.0.0.6\r\n\
               SIP1 Register Addr :10.0.0.6\r\n\
               SIP1 Register Port :5060\r\n\
               SIP1 Register User :202\r\n\
               SIP1 Register Pswd :s3<cr3t\r\n\
               SIP1 Register TTL  :3600\r\n\
               SIP1 Enable Reg    :1\r\n\
               SIP1 Transport     :0\r\n\
               SIP1 MWI Num       :*97\r\n\
               <PHONE CONFIG MODULE>\r\n\
               LCD Title          :Welcome, Ann\r\n\
               XML-PBook1 Name    :Directory\r\n\
               XML-PBook1 Addr    :http://10.0.0.6:8080/provision/yealink-phonebook.xml\r\n\
               <<END OF FILE>>\r\n";
        assert_eq!(told(|_| (), fanvil::render), expected);
        let more = told(
            |p| (p.name, p.admin_password, p.raw_overlay) = ("A\nSIP1 Enable Reg:0", Some("pw"), "<PHONE CONFIG MODULE>\nLCD Title          :Us\n"),
            fanvil::render,
        );
        assert!(more.contains("Account1 Password  :pw\r\n") && more.contains("Account2 Password  :pw\r\n"));
        assert!(more.contains("SIP1 Display Name  :ASIP1 Enable Reg:0\r\n"));
        assert!(more.ends_with("<PHONE CONFIG MODULE>\r\nLCD Title          :Us\r\n<<END OF FILE>>\r\n"));
    }

    #[test]
    fn a_phone_shows_what_it_is_told_and_calls_under_the_name() {
        let on = |vendor, xml| {
            let overlay: Vec<_> = on_screen(vendor, "Ann", "Welcome,\nAnn").into_iter().collect();
            render(vendor, xml, "000b82a1b2c3", "202", "Ann", "s", "10.0.0.6", 5060, "10.0.0.6", None, None, &overlay).1
        };
        let g = on("grandstream", false);
        assert!(g.contains("P270 = Welcome,Ann\n") && g.contains("P3 = Ann\n") && !g.contains("P270 = Ann"));
        let g = on("grandstream", true);
        assert!(g.contains("<P270>Welcome,Ann</P270>") && g.contains("<P3>Ann</P3>") && g.matches("<P270>").count() == 1);
        let y = on("yealink", false);
        assert!(y.contains("account.1.label = Welcome,Ann\n") && y.contains("account.1.display_name = Ann\n") && !y.contains("label = Ann"));
        assert_eq!(on_screen("grandstream", "Ann", "Ann"), None);
    }

    #[test]
    fn a_snom_asks_by_model_and_address() {
        let asked = parse_provision_target("snomD345-000413A11FA7.htm").unwrap();
        assert_eq!((asked.mac.as_str(), asked.of_snom, asked.wants_xml), ("000413a11fa7", true, false));
        assert!(parse_provision_target("snomD345.htm").is_none() && parse_provision_target("snomD345-firmware.htm").is_none());
        assert_eq!(vendor_from_user_agent("Mozilla/4.0 (compatible; snomD345-SIP 10.1.1)"), Some("snom"));
    }

    #[test]
    fn normalizes_colon_separated_with_cfg() {
        let r = parse_provision_target("AA:BB:CC:DD:EE:FF.cfg").unwrap();
        assert_eq!(r.mac, "aabbccddeeff");
        assert!(!r.wants_xml);
    }

    #[test]
    fn normalizes_hyphen_and_dot_separators() {
        assert_eq!(parse_provision_target("aa-bb-cc-dd-ee-ff").unwrap().mac, "aabbccddeeff");
        assert_eq!(parse_provision_target("aabb.ccdd.eeff").unwrap().mac, "aabbccddeeff");
    }

    #[test]
    fn normalizes_bare_lowercase_no_separators() {
        assert_eq!(parse_provision_target("0123456789ab").unwrap().mac, "0123456789ab");
    }

    #[test]
    fn uppercase_is_lowercased() {
        assert_eq!(parse_provision_target("0123456789AB.cfg").unwrap().mac, "0123456789ab");
    }

    #[test]
    fn accepts_grandstream_cfg_prefixed_names() {
        // Grandstream fetches cfg<mac>, cfg<mac>.cfg, and (newer firmware) cfg<mac>.xml. The MAC
        // it uses may be upper-case; all normalise to the same 12 lowercase hex.
        let bare = parse_provision_target("cfg000b82a1b2c3").unwrap();
        assert_eq!(bare.mac, "000b82a1b2c3");
        assert!(!bare.wants_xml);

        let cfg = parse_provision_target("cfg000b82a1b2c3.cfg").unwrap();
        assert_eq!(cfg.mac, "000b82a1b2c3");
        assert!(!cfg.wants_xml);

        let xml = parse_provision_target("cfg000B82A1B2C3.xml").unwrap();
        assert_eq!(xml.mac, "000b82a1b2c3");
        assert!(xml.wants_xml);
    }

    #[test]
    fn cfg_prefix_stripping_does_not_corrupt_a_bare_mac() {
        // A 12-hex MAC can never begin with the literal "cfg" (g is not hex), so stripping the
        // prefix is safe: "cf"-leading MACs are untouched.
        assert_eq!(parse_provision_target("cfaabbccddee").unwrap().mac, "cfaabbccddee");
    }

    #[test]
    fn junk_is_rejected() {
        assert_eq!(parse_provision_target("hello.cfg"), None);
        assert_eq!(parse_provision_target("not-a-mac"), None);
        assert_eq!(parse_provision_target(""), None);
        // Grandstream's model-specific / generic fallbacks are not MAC-addressable.
        assert_eq!(parse_provision_target("cfggrp2614.xml"), None);
        assert_eq!(parse_provision_target("cfg.xml"), None);
    }

    #[test]
    fn wrong_length_is_rejected() {
        // 10 hex chars — too short.
        assert_eq!(parse_provision_target("aabbccddee"), None);
        // 14 hex chars — too long.
        assert_eq!(parse_provision_target("aabbccddeeff00"), None);
    }

    #[test]
    fn non_hex_of_right_length_is_rejected() {
        // 12 chars but 'g'/'z' are not hex.
        assert_eq!(parse_provision_target("aabbccddeegg"), None);
        assert_eq!(parse_provision_target("zzzzzzzzzzzz"), None);
    }

    #[test]
    fn render_yealink_has_signature_and_account() {
        let (ct, body) = render("yealink", false, "aabbccddeeff", "1001", "Front Desk", "s3cr3t", "10.0.0.5", 5060, "10.0.0.5", None, None, &[]);
        assert_eq!(ct, "text/plain; charset=utf-8");
        // Yealink signature line.
        assert!(body.contains("account.1.sip_server.1.address = 10.0.0.5"));
        assert!(body.contains("account.1.user_name = 1001"));
        assert!(body.contains("account.1.sip_server.1.port = 5060"));
        // The real per-device secret is served, not a placeholder.
        assert!(body.contains("account.1.password = s3cr3t"));
        // The operator's display name lands on the LCD fields.
        assert!(body.contains("account.1.label = Front Desk"));
        assert!(body.contains("account.1.display_name = Front Desk"));
        // The Message key dials the *97 voicemail retrieval code.
        assert!(body.contains("voice_mail.number.1 = *97"));
        // The phone honours a remote check-sync reboot/re-provision NOTIFY.
        assert!(body.contains("sip.notify_reboot_enable = 1"));
        // The phone is pointed at the internal NTP source for time.
        assert!(body.contains("local_time.ntp_server1 = 10.0.0.5"));
        // No timezone configured → no timezone directive emitted.
        assert!(!body.contains("time_zone_name"));
        // No admin password configured → the phone's web UI is left untouched.
        assert!(!body.contains("static.security.user_password"));
    }

    #[test]
    fn render_yealink_emits_timezone_when_set() {
        // A dedicated internal NTP server + a POSIX timezone: both flow into the Yealink config.
        let (_ct, body) = render("yealink", false, "aabbccddeeff", "1001", "Front Desk", "s3cr3t", "10.0.0.5", 5060, "10.0.0.20", Some("PST8PDT"), None, &[]);
        // NTP points at the configured internal appliance, not the registrar.
        assert!(body.contains("local_time.ntp_server1 = 10.0.0.20"));
        assert!(body.contains("local_time.time_zone_name = PST8PDT"));
    }

    #[test]
    fn render_yealink_locks_web_ui_when_admin_password_set() {
        // A configured admin password locks the handset's web UI against guest tampering.
        let (_ct, body) = render("yealink", false, "aabbccddeeff", "1001", "Front Desk", "s3cr3t", "10.0.0.5", 5060, "10.0.0.5", None, Some("h0tel-lock"), &[]);
        assert!(body.contains("static.security.user_password = admin:h0tel-lock"));
    }

    #[test]
    fn render_grandstream_emits_real_pvalues() {
        let (ct, body) = render("grandstream", false, "aabbccddeeff", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", None, None, &[]);
        assert_eq!(ct, "text/plain; charset=utf-8");
        // Real Grandstream plain-text P-values the handset consumes — not the old readable block.
        assert!(body.contains("P271 = 1")); // account active
        assert!(body.contains("P35 = 1002")); // SIP User ID
        assert!(body.contains("P36 = 1002")); // Authenticate ID
        assert!(body.contains("P34 = s3cr3t")); // Authenticate Password
        assert!(body.contains("P47 = 10.0.0.6")); // SIP Server (signature line)
        assert!(body.contains("P270 = Room 101")); // account name (LCD label)
        assert!(body.contains("P3 = Room 101")); // display name
        assert!(body.contains("P33 = *97")); // Message key → voicemail retrieval code
        assert!(body.contains("P30 = 10.0.0.6")); // NTP time server → the internal source
        assert!(body.contains("P1409 = 0")); // TR-069/CWMP disabled → no "CPE connection failed"
        // A standard 5060 is left bare (no host:port) on P47.
        assert!(!body.contains("P47 = 10.0.0.6:5060"));
        // No timezone configured → no P64 emitted.
        assert!(!body.contains("P64"));
        // No admin password configured → no P2 emitted.
        assert!(!body.contains("P2 ="));
        // Must not regress to the old, non-consumable account.1.* block.
        assert!(!body.contains("account.1."));
    }

    #[test]
    fn render_grandstream_locks_web_ui_when_admin_password_set() {
        let (_ct, body) = render("grandstream", false, "aabbccddeeff", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", None, Some("h0tel-lock"), &[]);
        // P2 is the web-UI admin password.
        assert!(body.contains("P2 = h0tel-lock"));
    }

    #[test]
    fn render_grandstream_emits_p64_timezone_when_set() {
        let (_ct, body) = render("grandstream", false, "aabbccddeeff", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.20", Some("CET-1CEST"), None, &[]);
        assert!(body.contains("P30 = 10.0.0.20")); // NTP → configured internal appliance
        assert!(body.contains("P64 = CET-1CEST")); // self-defined timezone
    }

    #[test]
    fn render_grandstream_appends_nonstandard_port_to_p47() {
        let (_ct, body) = render("grandstream", false, "aabbccddeeff", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5070, "10.0.0.6", None, None, &[]);
        // A non-default SIP port rides on the server field as host:port.
        assert!(body.contains("P47 = 10.0.0.6:5070"));
    }

    #[test]
    fn render_grandstream_xml_wraps_the_same_pvalues() {
        let (ct, body) = render("grandstream", true, "000b82a1b2c3", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", Some("GMT0"), None, &[]);
        // Served as XML so the handset parses it as its cfg<mac>.xml document.
        assert_eq!(ct, "text/xml; charset=utf-8");
        // Timezone flows through as an XML P64 element when configured.
        assert!(body.contains("<P64>GMT0</P64>"));
        assert!(body.starts_with("<?xml"));
        assert!(body.contains("<gs_provision version=\"1\">"));
        // The MAC element lets the phone validate the file is for it.
        assert!(body.contains("<mac>000b82a1b2c3</mac>"));
        // Same P-values, in XML element form (signature line P47, plus SIP + NTP).
        assert!(body.contains("<P271>1</P271>"));
        assert!(body.contains("<P35>1002</P35>"));
        assert!(body.contains("<P47>10.0.0.6</P47>"));
        assert!(body.contains("<P33>*97</P33>")); // voicemail retrieval code
        assert!(body.contains("<P30>10.0.0.6</P30>"));
        assert!(body.contains("<P1409>0</P1409>")); // TR-069 disabled
        // No plain-text `P.. = ..` lines leaked into the XML.
        assert!(!body.contains("P271 = 1"));
    }

    #[test]
    fn grandstream_xml_escapes_special_characters() {
        // A display name with XML metacharacters must not break the document.
        let (_ct, body) = render("grandstream", true, "000b82a1b2c3", "1002", "A&B <Front>", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", None, None, &[]);
        assert!(body.contains("<P270>A&amp;B &lt;Front&gt;</P270>"));
        assert!(!body.contains("<Front>"));
    }

    #[test]
    fn vendor_detected_from_user_agent() {
        assert_eq!(vendor_from_user_agent("Grandstream GXP2170 1.0.11.34"), Some("grandstream"));
        assert_eq!(vendor_from_user_agent("Yealink SIP-T46S 66.85.0.5"), Some("yealink"));
        assert_eq!(vendor_from_user_agent("Fanvil X4"), Some("fanvil"));
        assert_eq!(vendor_from_user_agent("curl/8.0"), None);
    }

    #[test]
    fn render_polycom_falls_back_to_generic() {
        let (ct, body) = render("polycom", false, "aabbccddeeff", "1003", "Ext 1003", "s3cr3t", "10.0.0.7", 5060, "10.0.0.7", Some("EST5EDT"), None, &[]);
        assert_eq!(ct, "text/plain; charset=utf-8");
        // Generic signature: INI [account] section, not vendor-specific keys.
        assert!(body.contains("[account]"));
        assert!(body.contains("username=1003"));
        assert!(body.contains("password=s3cr3t"));
        assert!(!body.contains("account.1."));
        // The voicemail retrieval code flows into the generic block too.
        assert!(body.contains("voicemail_number=*97"));
        // Time source + timezone flow into the generic block too.
        assert!(body.contains("ntp_server=10.0.0.7"));
        assert!(body.contains("timezone=EST5EDT"));
    }

    #[test]
    fn render_unknown_vendor_falls_back_to_generic() {
        let (_ct, body) = render("unknown", false, "aabbccddeeff", "1004", "Warehouse", "s3cr3t", "10.0.0.8", 5060, "10.0.0.8", None, None, &[]);
        assert!(body.contains("[account]"));
        assert!(body.contains("registrar=10.0.0.8"));
        // Display name flows into the generic block too.
        assert!(body.contains("display_name=Warehouse"));
        // No timezone configured → no timezone directive.
        assert!(!body.contains("timezone="));
    }

    #[test]
    fn parse_overlay_reads_pairs_and_skips_noise() {
        let text = "# a comment\n; another\n\nP1350 = 1\n  P1348 =  3 \nphone_setting.backlight_time.1 = 30\nnot a pair line\n= novalue\nbad key! = x\n";
        let pairs = parse_overlay(text);
        assert_eq!(
            pairs,
            vec![
                ("P1350".to_string(), "1".to_string()),
                ("P1348".to_string(), "3".to_string()),
                ("phone_setting.backlight_time.1".to_string(), "30".to_string()),
            ]
        );
    }

    #[test]
    fn parse_overlay_keeps_equals_in_value() {
        // Only the first `=` splits key/value, so a value may itself contain `=`.
        let pairs = parse_overlay("P64 = GMT-5:30=odd\n");
        assert_eq!(pairs, vec![("P64".to_string(), "GMT-5:30=odd".to_string())]);
    }

    #[test]
    fn render_grandstream_appends_overlay_and_lets_it_override() {
        let overlay = vec![
            ("P1350".to_string(), "1".to_string()),   // a hardware setting CommOS does not model
            ("P33".to_string(), "*98".to_string()),  // deliberately collides with the built-in
        ];
        let (_ct, body) = render("grandstream", false, "aabbccddeeff", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", None, None, &overlay);
        // The operator's extra P-value is emitted.
        assert!(body.contains("P1350 = 1"));
        // Only the override is there, so it does not depend on which of two the phone takes.
        assert!(body.contains("P33 = *98") && !body.contains("P33 = *97"));
    }

    #[test]
    fn render_grandstream_xml_wraps_overlay_as_elements() {
        let overlay = vec![("P1350".to_string(), "1".to_string())];
        let (_ct, body) = render("grandstream", true, "000b82a1b2c3", "1002", "Room 101", "s3cr3t", "10.0.0.6", 5060, "10.0.0.6", None, None, &overlay);
        // The overlay is wrapped as an XML element, not a plain `P.. = ..` line.
        assert!(body.contains("<P1350>1</P1350>"));
        assert!(!body.contains("P1350 = 1"));
    }

    #[test]
    fn render_yealink_appends_overlay() {
        let overlay = vec![("phone_setting.backlight_time.1".to_string(), "30".to_string())];
        let (_ct, body) = render("yealink", false, "aabbccddeeff", "1001", "Front Desk", "s3cr3t", "10.0.0.5", 5060, "10.0.0.5", None, None, &overlay);
        assert!(body.contains("phone_setting.backlight_time.1 = 30"));
    }

    #[test]
    fn render_generic_appends_overlay_in_custom_section() {
        let overlay = vec![("brightness".to_string(), "5".to_string())];
        let (_ct, body) = render("unknown", false, "aabbccddeeff", "1004", "Warehouse", "s3cr3t", "10.0.0.8", 5060, "10.0.0.8", None, None, &overlay);
        assert!(body.contains("[custom]"));
        assert!(body.contains("brightness=5"));
    }
}
