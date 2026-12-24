//! `commosd` — the CommOS single self-contained binary (CMOS-14-DEP-001/010).
//!
//! One process runs the control plane and (a loopback of) the media plane, with the
//! transactional outbox relaying events to an in-process Event Bus. With no `pbx.yaml` it
//! boots on the **embedded SQLite** store — durable with zero external dependency
//! (ADR-0012) — so the artifact runs anywhere out of the box; PostgreSQL is the opt-in
//! multi-node / HA backend (CMOS-14-DEP-020).
//!
//! Operable under systemd (CMOS-14-DEP-002): clean start/stop, graceful drain on SIGTERM,
//! and a defined exit-code contract (see [`exit`]).

mod api;
mod audio;
mod bus;
mod config;
mod control;
mod files;
mod introspect;
mod media;
mod metrics;
mod net;
mod objectstore;
mod recorder;
mod relay;
mod sip;
mod state;
mod store;
mod telemetry;
mod tls;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::net::TcpListener;

use crate::bus::EventBus;
use crate::config::{Config, ConfigError};
use crate::control::routing::Routing;
use crate::introspect::RecentEvents;
use crate::media::{LoopbackMedia, MediaPlane, SipMedia};
use crate::relay::RelaySignal;
use crate::state::AppState;
use crate::store::MemStore;

/// Tenant the SIP ingress attributes registrations to, until SIP-domain→tenant mapping
/// lands (Volume 9). Matches the dev bearer token used elsewhere.
const SIP_DEFAULT_TENANT: &str = "01920000-0000-7000-8000-000000000001";

/// Exit-code contract (CMOS-14-DEP-002), following the BSD `sysexits.h` convention so
/// systemd and operators can distinguish failure classes.
mod exit {
    pub const OK: i32 = 0;
    /// EX_USAGE — bad invocation.
    pub const USAGE: i32 = 64;
    /// EX_CONFIG — configuration error.
    pub const CONFIG: i32 = 78;
    /// EX_UNAVAILABLE — a required service (e.g. the listener) could not start.
    pub const UNAVAILABLE: i32 = 69;
}

fn main() {
    // Parse args before the async runtime so `--help`/config errors exit cleanly.
    let (config_path, restore) = match parse_args() {
        Ok(p) => p,
        Err(code) => std::process::exit(code),
    };

    let load = || control::settings::Settings::load(&config_path);
    let (mut cfg, mut settings, mut said) = match load() {
        Ok(c) => c,
        Err(e) => {
            // Logging may not be up yet; write plainly to stderr.
            eprintln!("commosd: {e}");
            // Every config failure class maps to the same exit-code contract slot.
            let code = match e {
                ConfigError::InlineSecret(_)
                | ConfigError::Parse(_)
                | ConfigError::Io { .. }
                | ConfigError::UnresolvedSecret(_) => exit::CONFIG,
            };
            std::process::exit(code);
        }
    };

    telemetry::init(&cfg.log);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    if let Some(file) = restore {
        let password = std::env::var("COMMOS_BACKUP_PASSWORD").ok().or_else(|| cfg.backup.password.as_ref()?.resolve().ok());
        let data_dir = PathBuf::from(cfg.data_dir.trim_end_matches('/'));
        std::process::exit(match runtime.block_on(control::backup::prepare(data_dir, file, password)) {
            Ok(()) => {
                println!("The backup is sound. Restart commosd to put it in place (systemctl restart commosd).");
                exit::OK
            }
            Err(e) => {
                eprintln!("commosd: {e}");
                exit::UNAVAILABLE
            }
        });
    }

    // A backup being restored goes in place now, while nothing has the database open.
    let data_dir = PathBuf::from(&cfg.data_dir);
    match control::backup::finish_restore(&data_dir, Path::new(&cfg.sqlite_path())) {
        Ok(false) => {}
        Ok(true) => {
            tracing::warn!("backup restored; what it replaced is in {}/before-restore", data_dir.display());
            // What was chosen in the dashboard then has come with it.
            if let Ok(again) = load() {
                (cfg, settings, said) = again;
            }
        }
        Err(e) => tracing::error!("cannot put the restored backup in place: {e}"),
    }
    for s in said {
        tracing::warn!("{s}");
    }

    let restart = state::Restart::default();
    let code = runtime.block_on(run(cfg, settings, config_path, restart.clone()));
    drop(runtime);
    if restart.is_requested() && code == exit::OK {
        start_again();
    }
    std::process::exit(code);
}

/// Resolve the config path to use when `--config` is not given.
///
/// Historically the binary looked only at `./pbx.yaml`, but the installer writes the config to
/// the data dir (`/var/lib/commos/pbx.yaml` as root). So a bare `commosd` on an installed box
/// missed its own config and silently booted on defaults. Search the conventional locations, in
/// order, and use the first that exists:
///
/// 1. `$COMMOS_CONFIG` — explicit override (wins if set, even when the file is missing, so a
///    typo surfaces as a clear "cannot read config" error rather than a silent defaults boot),
/// 2. `./pbx.yaml` — the working-directory config (dev / `--data-dir ./data`),
/// 3. `/etc/commos/pbx.yaml` — the FHS config location,
/// 4. `/var/lib/commos/pbx.yaml` — where the installer writes it by default.
///
/// Falls back to `./pbx.yaml` (which `Config::load` reports as "booting with defaults") when none
/// exists, preserving the zero-config boot.
fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("COMMOS_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    const CANDIDATES: [&str; 3] =
        ["pbx.yaml", "/etc/commos/pbx.yaml", "/var/lib/commos/pbx.yaml"];
    for candidate in CANDIDATES {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("pbx.yaml")
}

/// The configuration file, and a backup to restore if one was named.
fn parse_args() -> Result<(PathBuf, Option<PathBuf>), i32> {
    let mut restore = None;
    let mut path = default_config_path();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                path = args
                    .next()
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        eprintln!("commosd: --config requires a path");
                        exit::USAGE
                    })?;
            }
            "--restore" => match args.next() {
                Some(file) => restore = Some(PathBuf::from(file)),
                None => {
                    eprintln!("commosd: --restore requires a backup file");
                    return Err(exit::USAGE);
                }
            },
            "-h" | "--help" => {
                println!(
                    "commosd {} — CommOS single-binary\n\n\
                     USAGE:\n  commosd [--config <pbx.yaml>]\n  \
                     commosd [--config <pbx.yaml>] --restore <backup.tar.gz>\n      \
                     check a backup and have it put in place at the next start; run it as the user\n      \
                     commosd runs as\n\n\
                     ENV:\n  RUST_LOG   override log level\n  \
                     COMMOS_BACKUP_PASSWORD   for an encrypted backup, if not the one in pbx.yaml\n",
                    env!("COMMOS_VERSION")
                );
                return Err(exit::OK);
            }
            "--version" => {
                println!("commosd {}", env!("COMMOS_VERSION"));
                return Err(exit::OK);
            }
            other => {
                eprintln!("commosd: unknown argument '{other}'");
                return Err(exit::USAGE);
            }
        }
    }
    Ok((path, restore))
}

/// Run this program again, in place of this one. Returns only if that fails; then the exit code makes
/// systemd do it.
fn start_again() {
    tracing::info!("starting again");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut args = std::env::args_os();
        let name = args.next().unwrap_or_default();
        // It may have been replaced by a newer one since we started.
        let program = std::env::current_exe().ok().filter(|p| p.exists()).unwrap_or_else(|| name.into());
        let error = std::process::Command::new(program).args(args).exec();
        tracing::error!("cannot start again: {error}");
    }
    std::process::exit(exit::UNAVAILABLE);
}

async fn run(cfg: Config, chosen: control::settings::Settings, config_path: PathBuf, restart: state::Restart) -> i32 {
    // --- wire the subsystems ---------------------------------------------------------
    let recent = RecentEvents::new();
    let bus = EventBus::new(recent.clone());

    // Select the system-of-record binding. Callers below are identical whichever binding
    // is chosen (CMOS-14-DEP-042).
    let store: Arc<dyn store::Store> = match select_store(&cfg).await {
        Ok(s) => s,
        Err(code) => return code,
    };

    let (fact_tx, mut fact_rx) = tokio::sync::mpsc::unbounded_channel::<media::MediaFact>();
    // With SIP on, the control plane's commands act on real phones. Without it there are none, and
    // calls are simulated so the API can still be exercised.
    let sip_enabled = cfg.sip_listen.is_some() || cfg.sips_listen.is_some();
    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    let media: Arc<dyn MediaPlane> = if sip_enabled {
        Arc::new(SipMedia(command_tx))
    } else {
        Arc::new(LoopbackMedia::new(fact_tx))
    };
    let signal = RelaySignal::new();
    let policy = control::policy::PolicyLimits {
        allow_international: cfg.allow_international,
        max_concurrent_calls: cfg.max_concurrent_calls,
    };
    if !policy.allow_international {
        tracing::info!("origination policy: international calling BLOCKED (set allow_international to permit)");
    }
    let routing = Routing::new(
        store.clone(),
        media,
        signal.clone(),
        policy,
        cfg.default_country_code.clone(),
    );
    let messaging = control::messaging::MessagingService::new(store.clone(), signal.clone());
    let realtime = control::realtime::RealtimeService::new(store.clone(), signal.clone());
    let queues = control::queue::QueueService::new(store.clone(), signal.clone());
    let ringing = control::ringing::RingingService::new(store.clone(), signal.clone());
    // Routing programs (Volume 2/7): versioned CallFlows with publish/rollback, and IVR nodes.
    let call_flows = control::callflow::CallFlowService::new(store.clone(), signal.clone());
    let ivrs = control::ivr::IvrService::new(store.clone(), signal.clone());
    // PSTN / SIP trunking (Volume 7): carriers, gateways, trunks (outbound), inbound DIDs.
    let trunking = control::trunking::TrunkingService::new(store.clone(), signal.clone());
    let provisioning = control::provisioning::Provisioning::new(store.clone(), signal.clone());
    let webhooks = control::webhooks::WebhookService::new(store.clone(), signal.clone());
    // Object storage: local filesystem by default; S3-compatible when configured + built with
    // the `s3` feature. Recordings, voicemail, exports, and diagnostics all sit on it.
    let blob_store = match select_object_store(&cfg) {
        Ok(s) => s,
        Err(code) => return code,
    };
    // Recordings may live in a directory of their own (e.g. a NAS mount) beside that store.
    let (blob_store, recording_store) = match cfg.recordings_dir() {
        Some(dir) => {
            let recordings: Arc<dyn objectstore::ObjectStore> =
                Arc::new(objectstore::LocalObjectStore::recordings(dir));
            let both: Arc<dyn objectstore::ObjectStore> = Arc::new(objectstore::WithRecordingsDir {
                default: blob_store,
                recordings: recordings.clone(),
            });
            (both, recordings)
        }
        None => (blob_store.clone(), blob_store),
    };
    let objects = control::objects::ObjectService::new(blob_store, store.clone(), signal.clone());
    // Call recording (Volume 7): RTP audio is streamed to storage as-is during the call and
    // indexed by a Recording. Off by default; enabled per-deployment via `record_calls`.
    let mut recordings = control::recordings::RecordingService::new(
        objects.clone(),
        recording_store,
        store.clone(),
        signal.clone(),
    );
    if let Some(days) = cfg.recordings_keep_days() {
        tracing::info!(days, "call recordings older than this will be deleted");
        recordings.start_expiry(days);
    }
    if cfg.record_calls {
        let min_free = cfg.recordings_min_free_mb.saturating_mul(1024 * 1024);
        let mut spool: Vec<recorder::SpoolRoot> = Vec::new();
        if let Some(dir) = cfg.recordings_dir() {
            spool.push(recorder::SpoolRoot { path: dir.into(), must_exist: true, min_free });
        }
        spool.push(recorder::SpoolRoot { path: cfg.objects_dir().into(), must_exist: false, min_free });
        let started = recorder::node_id(&cfg.data_dir).and_then(|node| recordings.start(spool, node));
        if let Err(e) = started {
            tracing::error!("cannot start call recording: {e}");
            return exit::UNAVAILABLE;
        }
    }
    // Voicemail (Volume 7): a caller's audio captured when a callee does not answer, stored
    // as-is on the object store and indexed by a Voicemail. Reuses the recording capture path.
    let voicemails =
        control::voicemail::VoicemailService::new(objects.clone(), store.clone(), signal.clone());
    let metrics = metrics::Metrics::new();
    let agents = control::agents::AgentRegistry::new(store.clone(), signal.clone());
    let registrations = control::registrations::RegistrationRegistry::new();

    // Bearer-auth config: resolve the JWT secret (if any); dev tokens on by default.
    //
    // Secure-by-default with zero operator burden: when no `jwt_secret` is configured we
    // auto-generate a strong one and persist it under the data dir, so real signed-JWT auth is
    // always available for remote callers out of the box. The unsigned `tenant:<uuid>` dev
    // token still works, but only from a trusted (loopback/LAN) peer — see `api::peer`.
    let jwt_secret = match &cfg.jwt_secret {
        Some(secret) => match secret.resolve() {
            Ok(s) => Some(s.into_bytes()),
            Err(e) => {
                tracing::error!("{e}");
                return exit::CONFIG;
            }
        },
        None => match ensure_secret(&cfg.data_dir, "jwt.key") {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!("cannot establish a JWT signing secret: {e}");
                return exit::CONFIG;
            }
        },
    };
    let auth = api::auth::AuthConfig { jwt_secret, dev_tokens: cfg.dev_tokens };
    if auth.jwt_secret.is_some() {
        tracing::info!(dev_tokens = cfg.dev_tokens, "bearer auth: HS256 JWT verification enabled");
    }

    // Admin auth: resolve the admin password (if referenced). When set, the privileged setup
    // routes require an admin session; when unset, admin auth stays in dev mode (any tenant
    // bearer acts as admin) so zero-config local setup keeps working (CMOS-14-DEP-083).
    let admin_password = match &cfg.admin_password {
        Some(secret) => match secret.resolve() {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!("{e}");
                return exit::CONFIG;
            }
        },
        None => None,
    };
    // Phone web-UI admin password (if referenced): resolved once here and pushed into every
    // provisioned phone config so a guest cannot log into the handset and change its settings.
    // A bad reference is fatal — better to fail startup than silently ship unlocked phones.
    let phone_admin_password = match &cfg.phone_admin_password {
        Some(secret) => match secret.resolve() {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!("{e}");
                return exit::CONFIG;
            }
        },
        None => None,
    };
    let admin = api::admin::AdminAuth::new(admin_password);
    if admin.is_dev_mode() {
        tracing::warn!("admin auth: DEV MODE (no admin_password set) — any tenant bearer acts as admin");
    } else {
        tracing::info!("admin auth: enabled — privileged setup requires POST /admin/login");
    }

    let default_tenant = commos_core::common::Uuid::parse(SIP_DEFAULT_TENANT)
        .expect("valid default SIP tenant");
    let dial_tables = Arc::new(control::dialtable::DialTables::new(store.clone()));
    let door = Arc::new(sip::door::Door::default());

    let pin_key = match ensure_secret(&cfg.data_dir, "pin.key") {
        Ok(k) => k,
        Err(e) => {
            tracing::error!("cannot establish a key to keep PINs with: {e}");
            return exit::CONFIG;
        }
    };
    let identities = control::identities::Identities::new(store.clone(), routing.clone(), &pin_key);
    let phones = control::phones::Phones::new(store.clone(), routing.clone(), registrations.clone());
    let audit = control::audit::Audit::new(store.clone(), routing.clone());
    let certificates = certificates(&cfg, default_tenant, store.clone(), routing.clone());
    #[cfg(feature = "tls")]
    let encrypt = match cfg.sips_listen.or(cfg.https_listen) {
        None => None,
        Some(_) => match certificates.served().await {
            Ok(c) => Some(tokio_rustls::TlsAcceptor::from(c.server_config())),
            Err(e) => {
                tracing::error!("there is no certificate to encrypt connections with: {e}");
                return exit::CONFIG;
            }
        },
    };
    #[cfg(not(feature = "tls"))]
    if cfg.sips_listen.or(cfg.https_listen).is_some() {
        tracing::warn!("sips_listen and https_listen need a commosd that was built with TLS; they are OFF");
    }
    let backup_password = match cfg.backup.password.as_ref().map(|p| p.resolve()).transpose() {
        Ok(p) => p,
        Err(e) => {
            tracing::error!("backup.password: {e}");
            return exit::CONFIG;
        }
    };
    let backups = control::backup::Backups::new(
        control::backup::Settings {
            data_dir: cfg.data_dir.trim_end_matches('/').into(),
            dir: cfg.backup_dir().into(),
            config: Some(config_path),
            password: backup_password,
            keep: cfg.backup.keep,
            recordings: cfg.backup.recordings,
        },
        store.clone(),
        default_tenant,
    );
    let mailer = cfg.smtp.as_ref().map(|smtp| Arc::new(control::smtp::SmtpTransport::from(smtp)));
    let automations = control::automations::Automations::new(store.clone(), routing.clone(), mailer.clone());

    // SIP signalling ingress (Volume 7): phones and carriers, of every organisation on this box.
    let mut exchange = None;
    if sip_enabled {
        // Load the music-on-hold loop once (operator `.ulaw` files, or a synthesised tune).
        let moh = std::sync::Arc::new(sip::moh::MohSource::load(&cfg.moh_dir()));
        moh.prepare();
        tracing::info!(
            synthesised = moh.synthesised, loop_ms = moh.loop_ms(), enabled = cfg.music_on_hold,
            "music-on-hold source loaded"
        );
        let settings = sip::Settings {
                media_ip: cfg.media_ip,
                external_ip: cfg.external_ip,
                tenant: default_tenant,
                require_auth: cfg.require_sip_auth,
                realm: cfg.sip_realm.clone(),
                record_calls: cfg.record_calls,
                voicemail_enabled: cfg.voicemail_enabled,
                on_decline: cfg.on_decline,
                no_answer: sip::server::RING * cfg.no_answer_rings.max(1),
                default_cc: cfg.default_country_code.clone(),
                emergency_numbers: cfg.emergency_numbers.clone(),
                srtp: cfg.srtp,
                trunk_srtp: cfg.trunk_srtp,
                sounds_dir: cfg.sounds_dir(),
                display_name_file: cfg.display_name_file(),
                music_on_hold: cfg.music_on_hold,
                timezone: cfg.timezone.clone(),
        };
        let services = sip::Services {
                registrations: registrations.clone(),
                routing: routing.clone(),
                store: store.clone(),
                table: dial_tables.of(default_tenant),
                recordings: recordings.clone(),
                voicemails: voicemails.clone(),
                ivrs: ivrs.clone(),
                objects: objects.clone(),
                moh,
                trunking: trunking.clone(),
                ringing: control::ringing::RingingService::new(store.clone(), signal.clone()),
                provisioning: provisioning.clone(),
                phones: phones.clone(),
                identities: identities.clone(),
            door: door.clone(),
            tls: tls::client(),
        };
        let open = {
            let tables = dial_tables.clone();
            move |tenant| {
                let settings = sip::Settings { tenant, ..settings.clone() };
                let services = sip::Services { table: tables.of(tenant), ..services.clone() };
                Arc::new(sip::SipServer::new(settings, services))
            }
        };
        let server = sip::Exchange::new(door.clone(), open(default_tenant));
        exchange = Some(server.clone());
        tokio::spawn(server.clone().control_loop(command_rx));
        server.warn_about_shadowed_extensions().await;
        // Take in organisations as they come and go.
        {
            let (server, store) = (server.clone(), store.clone());
            tokio::spawn(async move {
                loop {
                    match store.organisations().await {
                        Ok(all) => server.set_members(&all, &open),
                        Err(e) => tracing::warn!(error = %e, "cannot look up who shares this box"),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            });
        }
        if cfg.require_sip_auth {
            tracing::info!(realm = %cfg.sip_realm, "SIP digest auth: REQUIRED");
        } else {
            tracing::warn!("SIP digest auth: DISABLED (REGISTER accepted unauthenticated) — enable require_sip_auth before exposing SIP");
        }
        if cfg.record_calls {
            tracing::info!(
                dir = cfg.recordings_dir().unwrap_or("(object storage)"),
                "call recording: ENABLED (caller audio streamed to storage as-is)"
            );
        }
        if cfg.voicemail_enabled {
            let sounds_dir = cfg.sounds_dir();
            let have_greeting = std::path::Path::new(&format!("{sounds_dir}/en/vm-intro.ulaw")).is_file();
            tracing::info!(
                no_answer_rings = cfg.no_answer_rings,
                sounds_dir = %sounds_dir,
                prompts = if have_greeting { "installed (spoken greeting)" } else { "not found (synthesized beep only)" },
                "voicemail: ENABLED (record-on-no-answer for internal extensions; MWI via SIP NOTIFY)"
            );
        } else {
            tracing::info!("voicemail: DISABLED (an unanswered caller is told so)");
        }
        if cfg.srtp {
            tracing::info!("SRTP: ENABLED (for phones that connect over TLS)");
        } else {
            tracing::info!("SRTP: DISABLED (media answered in the clear even when offered)");
        }

        // UDP ingress. With only TLS phones it is still needed for trunks; any port will do.
        let trunks_only = std::net::SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), 0);
        {
            let sip_addr = cfg.sip_listen.unwrap_or(trunks_only);
            // The #1 misconfiguration that silently breaks audio: SIP is reachable on the LAN but
            // the SDP advertises a loopback RTP address, so calls connect and no one can hear
            // anything. Warn loudly with the address to use (detected LAN IP if we can find one).
            if cfg.media_ip.is_loopback() && !sip_addr.ip().is_loopback() {
                let suggestion = control::onboarding::primary_host_ip()
                    .filter(|ip| !ip.is_loopback())
                    .map(|ip| format!(" — set `media_ip: \"{ip}\"` in pbx.yaml"))
                    .unwrap_or_else(|| " — set `media_ip` to this host's LAN IP in pbx.yaml".to_string());
                tracing::warn!(
                    media_ip = %cfg.media_ip, sip = %sip_addr,
                    "media_ip is loopback but SIP listens on {sip_addr}: real phones will register \
                     and connect, but NO AUDIO will flow{suggestion} (or run scripts/install.sh)."
                );
            }
            let udp = server.clone();
            let known = phones_file(&cfg);
            tokio::spawn(async move {
                if let Err(e) = udp.run(sip_addr, &known).await {
                    tracing::error!("SIP ingress stopped: {e}");
                }
            });
            tracing::info!(addr = %sip_addr, "SIP signalling ingress listening (UDP)");
        }

        // Phones may prefer a connection, encrypted or not.
        let mut listeners = Vec::new();
        listeners.extend(cfg.sip_listen.map(|a| (a, None)));
        #[cfg(feature = "tls")]
        listeners.extend(cfg.sips_listen.map(|a| (a, encrypt.clone())));
        for (addr, encrypt) in listeners {
            let server = server.clone();
            tokio::spawn(async move {
                if let Err(e) = sip::stream::listen(server, addr, encrypt).await {
                    tracing::error!(%addr, "cannot take SIP connections: {e}");
                }
            });
        }
    }

    // Media-fact loop: apply media→control facts (ring/answer/…) to Call state and emit their
    // events (CMOS-03-ARCH-003). In the single binary this is an in-process channel; in the
    // split-media topology it is the media node's fact stream — same control-plane logic.
    {
        let routing = routing.clone();
        tokio::spawn(async move {
            while let Some(fact) = fact_rx.recv().await {
                if let Err(e) = routing.apply_fact(fact).await {
                    tracing::warn!("failed to apply media fact: {e}");
                }
            }
        });
    }

    let bind = cfg.listen.to_string();
    let refresher = control::refresh::Refresher::new(store.clone(), registrations.clone(), exchange.clone(), cfg.media_ip, Default::default());
    let server_name = server_name(&cfg, default_tenant, &store, &certificates).await;
    let app_state = AppState {
        exchange,
        store: store.clone(),
        routing,
        messaging,
        realtime,
        queues,
        ringing,
        call_flows,
        ivrs,
        trunking,
        provisioning,
        webhooks,
        objects,
        recordings,
        voicemails,
        metrics: metrics.clone(),
        agents,
        registrations,
        auth,
        admin,
        media_ip: cfg.media_ip,
        server_name,
        sip_port: cfg.sip_listen.map(|a| a.port()).unwrap_or(5060),
        dial_tables,
        ntp_server: cfg.ntp_server.clone(),
        timezone: cfg.timezone.clone(),
        phone_admin_password,
        provision_dir: cfg.provision_dir(),
        storage_location: describe_storage(&cfg),
        identities: identities.clone(),
        keys: control::keys::Keys::new(store.clone()),
        audit,
        automations: automations.clone(),
        phones: phones.clone(),
        refresher,
        secret_refs: secret_refs(&cfg),
        door: door.clone(),
        certificates: certificates.clone(),
        backups: backups.clone(),
        restart: restart.clone(),
        settings: chosen,
        phone_encryption: cfg.phone_encryption && cfg.sips_listen.is_some() && cfg!(feature = "tls"),
        sips_port: cfg.sips_listen.map(|a| a.port()),
        https_port: cfg.https_listen.filter(|_| cfg!(feature = "tls")).map(|a| a.port()),
        bus: bus.clone(),
        recent,
        ready: Default::default(),
        started_at: commos_core::common::Timestamp::now(),
    };
    tokio::spawn(control::housekeeping::run(control::housekeeping::Rounds {
        phones,
        identities,
        objects: app_state.objects.clone(),
        store: store.clone(),
        owner: default_tenant,
        door,
        certificates,
        backups,
        zone: control::flow::default_zone(cfg.timezone.as_deref()),
    }));

    // --- shutdown plumbing -----------------------------------------------------------
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Outbox relay (CMOS-03-ARCH-030). Owns its own store handle and drains on shutdown.
    let relay_handle = tokio::spawn(relay::run(
        store.clone(),
        bus.clone(),
        signal.clone(),
        shutdown_rx.clone(),
    ));

    // Webhook dispatcher (Volume 5 §EVT-014): deliver relayed events to registered endpoints.
    tokio::spawn(control::webhooks::run(
        store.clone(),
        signal.clone(),
        app_state.webhooks.cache.clone(),
        bus.clone(),
        shutdown_rx.clone(),
    ));
    tokio::spawn(automations.run(bus.clone(), shutdown_rx.clone()));

    // Voicemail-to-email dispatcher (optional): email new voicemails to the mailbox owner.
    // Runs only when an `smtp:` relay is configured. A password that fails to resolve disables
    // the feature (warn) rather than failing boot — telephony must not depend on the mailer.
    if let (Some(smtp_cfg), Some(mailer)) = (&cfg.smtp, mailer) {
        let mailboxes: std::collections::HashMap<String, Vec<String>> = smtp_cfg
            .mailboxes
            .iter()
            .map(|(k, v)| {
                (k.clone(), control::voicemail_email::VoicemailEmailer::parse_recipients(v))
            })
            .filter(|(_, v)| !v.is_empty())
            .collect();
        let emailer = control::voicemail_email::VoicemailEmailer::new(
            mailer,
            mailboxes,
            smtp_cfg.attach_audio,
            store.clone(),
            app_state.voicemails.clone(),
        );
        tokio::spawn(emailer.run(bus.clone(), shutdown_rx.clone()));
        tracing::info!(relay = %smtp_cfg.host, "voicemail-to-email enabled");
    }

    // Metrics collector: fold the relayed event stream into counters. Subscribing to the bus
    // keeps the control plane free of metrics plumbing (Volume 15 §OBS-010).
    {
        let metrics = metrics.clone();
        let mut rx = bus.subscribe();
        let mut shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.changed() => { if *shutdown.borrow() { break; } }
                    recv = rx.recv() => match recv {
                        Ok(ev) => {
                            if let Some(t) = ev.get("type").and_then(|v| v.as_str()) {
                                metrics.on_event(t);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
    }

    // --- bind & serve ----------------------------------------------------------------
    let listener = match TcpListener::bind(cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(addr = %cfg.listen, "cannot bind listener: {e}");
            return exit::UNAVAILABLE;
        }
    };

    let router = api::router(app_state.clone());

    #[cfg(feature = "tls")]
    if let (Some(addr), Some(encrypt)) = (cfg.https_listen, encrypt) {
        let router = router.clone().layer(axum::Extension(api::webphone::Encrypted));
        tokio::spawn(async move {
            if let Err(e) = api::https::serve(addr, encrypt, router).await {
                tracing::error!(%addr, "cannot serve the dashboard over HTTPS: {e}");
            }
        });
    }

    // Warm-up done: mark ready so the load balancer admits this node (CMOS-14-DEP-033).
    app_state.set_ready(true);
    tracing::info!(
        addr = %bind,
        version = env!("COMMOS_VERSION"),
        arch = std::env::consts::ARCH,
        "commosd ready"
    );

    let state_for_shutdown = app_state.clone();
    let stopping = Arc::new(tokio::sync::Notify::new());
    let stop = stopping.clone();
    let graceful = async move {
        tokio::select! {
            _ = wait_for_signal() => {}
            _ = restart.requested() => {}
        }
        // Drain: report not-ready first so the LB stops sending new work, then let
        // in-flight requests finish (CMOS-14-DEP-051).
        tracing::info!("shutdown signal received — draining");
        state_for_shutdown.set_ready(false);
        let _ = shutdown_tx.send(true);
        stop.notify_one();
    };

    // Serve with peer connection info so extractors can classify each request by its source
    // address (loopback/private = trusted LAN, public = must authenticate). See `api::peer`.
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(graceful);
    // Somebody watching the event stream would keep us here for as long as they like.
    let enough = async {
        stopping.notified().await;
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    };
    tokio::select! {
        r = async { serve.await } => if let Err(e) = r {
            tracing::error!("server error: {e}");
            return exit::UNAVAILABLE;
        },
        _ = enough => {}
    }

    // Phones do not sign in again just because we were away.
    if let Err(e) = app_state.registrations.save(&phones_file(&cfg)) {
        tracing::warn!("cannot note which phones are connected; they are back once they sign in again: {e}");
    }

    // Let the relay finish its final drain.
    let _ = relay_handle.await;
    tracing::info!("commosd stopped cleanly");
    exit::OK
}

/// Which phones were connected when we stopped, for when we start again.
fn phones_file(cfg: &Config) -> PathBuf {
    PathBuf::from(format!("{}/phones.json", cfg.data_dir.trim_end_matches('/')))
}

/// This box's name, if what is configured can be one.
fn name_of(said: &str) -> Option<String> {
    let name = said.trim().trim_end_matches('.').to_ascii_lowercase();
    control::settings::is_name(&name).then_some(name)
}

/// The name phones are told, after a look at what could go wrong with it.
async fn server_name(
    cfg: &Config,
    owner: commos_core::common::Uuid,
    store: &Arc<dyn store::Store>,
    certificates: &control::certificates::Certificates,
) -> Option<String> {
    let said = cfg.server_name.as_deref()?;
    let Some(name) = name_of(said) else {
        tracing::warn!("server_name must be a name like pbx.example.com, not {said:?}; phones are told the address instead");
        return None;
    };
    let others = store.organisations().await.unwrap_or_default();
    if others.iter().any(|o| o.base.id != owner && sip::server::domain_of(o).as_deref() == Some(&name)) {
        tracing::warn!("{name} is the SIP domain of one of the organisations here, so it cannot be this box's name too; phones are told the address instead");
        return None;
    }
    if certificates.is_operators() && !certificates.is_operators_for(&name) {
        tracing::warn!("the certificate in sip_tls_cert is not for {name}: phones may refuse to connect");
    }
    let (asked, ours) = (name.clone(), cfg.media_ip);
    tokio::spawn(async move {
        match tokio::net::lookup_host((asked.as_str(), 0)).await.map(|mut a| a.any(|a| a.ip() == ours)) {
            Ok(true) => {}
            Ok(false) => tracing::warn!("{asked} leads elsewhere than to {ours}, seen from here: phones may not find this box"),
            Err(e) => tracing::warn!("{asked} cannot be found from here ({e}): phones may not find this box"),
        }
    });
    Some(name)
}

/// This box's certificates: the operator's own if they named one.
fn certificates(
    cfg: &Config,
    owner: commos_core::common::Uuid,
    store: Arc<dyn store::Store>,
    routing: Routing,
) -> control::certificates::Certificates {
    let files = match (&cfg.sip_tls_cert, &cfg.sip_tls_key) {
        (Some(chain), Some(key)) => Some(control::certificates::Files { chain: chain.clone(), key: key.clone() }),
        (None, None) => None,
        _ => {
            tracing::warn!("sip_tls_cert and sip_tls_key go together; using a certificate of our own instead");
            None
        }
    };
    let mut names: Vec<String> = vec![cfg.media_ip.to_string()];
    names.extend(cfg.external_ip.map(|ip| ip.to_string()));
    names.extend(cfg.server_name.as_deref().and_then(name_of));
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_ascii_lowercase();
    if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        names.push(format!("{host}.local"));
        names.push(host);
    }
    control::certificates::Certificates::new(&cfg.data_dir, owner, names, files, store, routing)
}

/// Where each secret in the configuration is kept.
fn secret_refs(cfg: &Config) -> Arc<[(String, String)]> {
    let all = [
        ("admin password", &cfg.admin_password),
        ("phone admin password", &cfg.phone_admin_password),
        ("API token key", &cfg.jwt_secret),
        ("database", &cfg.database_url),
        ("SIP TLS key", &cfg.sip_tls_key),
        ("backup password", &cfg.backup.password),
        ("email password", &cfg.smtp.as_ref().and_then(|s| s.password.clone())),
    ];
    all.into_iter().filter_map(|(name, s)| Some((name.to_string(), s.as_ref()?.ref_uri.clone()))).collect()
}

/// Establish an HS256 JWT signing secret when the operator has not configured one, so signed
/// bearer auth works for remote callers with zero setup. The secret is generated once from the
/// OS CSPRNG and persisted at `{data_dir}/secrets/jwt.key` (0600 on unix) so tokens survive
/// restarts; subsequent boots reuse it. A configured `jwt_secret` reference always takes
/// precedence over this and this path is not reached.
fn ensure_secret(data_dir: &str, name: &str) -> Result<Vec<u8>, String> {
    let dir = format!("{}/secrets", data_dir.trim_end_matches('/'));
    let path = format!("{dir}/{name}");

    // Reuse an existing secret if we already generated one.
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() >= 32 {
            tracing::info!(path = %path, "bearer auth: using auto-generated JWT secret");
            return Ok(bytes);
        }
        // A too-short/truncated file is unusable; fall through and regenerate.
        tracing::warn!(path = %path, "existing JWT secret is too short; regenerating");
    }

    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {dir}: {e}"))?;

    // 32 bytes (256 bits) from the OS CSPRNG.
    let mut secret = [0u8; 32];
    getrandom::getrandom(&mut secret).map_err(|e| format!("CSPRNG: {e}"))?;

    files::write_private(Path::new(&path), &secret).map_err(|e| format!("writing {path}: {e}"))?;

    tracing::warn!(
        path = %path,
        "bearer auth: generated a new JWT signing secret (persisted). Mint tenant JWTs with it \
         for remote API access; the tenant:<uuid> dev token works only from the local network."
    );
    Ok(secret.to_vec())
}

/// Choose the system-of-record binding from config, connecting/opening it.
///
/// Default (no `database_url`): the **embedded SQLite** store — durable with zero external
/// dependency (ADR-0012), the right fit for a single box / Raspberry Pi. `postgres://…`
/// selects PostgreSQL (multi-node / HA); `memory://` selects the ephemeral in-process store.
/// A human-readable, secret-free description of where the system of record lives — shown to the
/// operator at the end of onboarding so they know exactly where their configuration was saved.
/// Mirrors [`select_store`]'s branching. Never echoes a resolved DSN (it may carry credentials):
/// PostgreSQL is named without its connection string; SQLite paths are safe and are made absolute.
fn describe_storage(cfg: &Config) -> String {
    let abs = |p: &str| {
        std::fs::canonicalize(p)
            .ok()
            .map(|x| x.display().to_string())
            .unwrap_or_else(|| p.to_string())
    };
    match &cfg.database_url {
        None => format!("embedded SQLite database at {}", abs(&cfg.default_sqlite_path())),
        Some(secret) => match secret.resolve() {
            Ok(d) if d.starts_with("postgres://") || d.starts_with("postgresql://") => {
                "an external PostgreSQL database (configured via database_url)".to_string()
            }
            Ok(d) if d == "memory://" || d == ":memory:" => {
                "an in-process memory store — NOT durable, lost on restart".to_string()
            }
            Ok(d) => {
                let path = d.strip_prefix("sqlite:").unwrap_or(&d);
                format!("SQLite database at {}", abs(path))
            }
            // Can't resolve the reference here; don't guess or leak it.
            Err(_) => "the database referenced by database_url".to_string(),
        },
    }
}

async fn select_store(cfg: &Config) -> Result<Arc<dyn store::Store>, i32> {
    let dsn = match &cfg.database_url {
        Some(secret) => match secret.resolve() {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("{e}");
                return Err(exit::CONFIG);
            }
        },
        None => {
            let path = cfg.default_sqlite_path();
            tracing::info!(path = %path, "system of record: embedded SQLite (durable, zero external dependency)");
            return store::SqliteStore::connect(&path)
                .await
                .map(|s| Arc::new(s) as Arc<dyn store::Store>)
                .map_err(|e| {
                    tracing::error!("cannot open SQLite database: {e}");
                    exit::UNAVAILABLE
                });
        }
    };

    if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        store::PgStore::connect(&dsn)
            .await
            .map(|s| {
                tracing::info!("system of record: PostgreSQL");
                Arc::new(s) as Arc<dyn store::Store>
            })
            .map_err(|e| {
                tracing::error!("cannot reach PostgreSQL: {e}");
                exit::UNAVAILABLE
            })
    } else if dsn == "memory://" || dsn == ":memory:" {
        tracing::warn!("system of record: in-process store (ephemeral — not durable across restarts)");
        Ok(Arc::new(MemStore::new()))
    } else {
        // Anything else is a SQLite path/DSN (`sqlite:foo.db` or a bare path).
        let path = dsn.strip_prefix("sqlite:").unwrap_or(&dsn).to_string();
        store::SqliteStore::connect(&path)
            .await
            .map(|s| {
                tracing::info!(path = %path, "system of record: SQLite");
                Arc::new(s) as Arc<dyn store::Store>
            })
            .map_err(|e| {
                tracing::error!("cannot open SQLite database: {e}");
                exit::UNAVAILABLE
            })
    }
}

/// Choose the object-storage backend from config. Default (no `object_storage`): the local
/// filesystem under `{data_dir}/objects` — durable with zero external dependency. `s3://<bucket>`
/// selects S3-compatible storage, which requires a build with `--features s3` and credentials in
/// the environment (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`).
fn select_object_store(cfg: &Config) -> Result<Arc<dyn objectstore::ObjectStore>, i32> {
    match &cfg.object_storage {
        Some(url) if url.starts_with("s3://") => {
            #[cfg(feature = "s3")]
            {
                let bucket = url.trim_start_matches("s3://").trim_end_matches('/');
                if bucket.is_empty() {
                    tracing::error!("object_storage 's3://' requires a bucket name (e.g. s3://my-bucket)");
                    return Err(exit::CONFIG);
                }
                let ak = std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_default();
                let sk = std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_default();
                if ak.is_empty() || sk.is_empty() {
                    tracing::error!(
                        "S3 object storage needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the environment"
                    );
                    return Err(exit::CONFIG);
                }
                match objectstore::S3ObjectStore::new(
                    bucket,
                    cfg.s3_region.clone(),
                    cfg.s3_endpoint.clone(),
                    ak,
                    sk,
                    cfg.s3_path_style,
                ) {
                    Ok(s) => {
                        tracing::info!(bucket, endpoint = ?cfg.s3_endpoint, "object storage: S3-compatible");
                        Ok(Arc::new(s))
                    }
                    Err(e) => {
                        tracing::error!("cannot initialise S3 object storage: {e}");
                        Err(exit::UNAVAILABLE)
                    }
                }
            }
            #[cfg(not(feature = "s3"))]
            {
                let _ = url;
                tracing::error!(
                    "object_storage is set to 's3://' but this binary was built without the `s3` feature — rebuild with `cargo build --features s3`"
                );
                Err(exit::CONFIG)
            }
        }
        _ => {
            let root = cfg.objects_dir();
            tracing::info!(path = %root, "object storage: local filesystem");
            Ok(Arc::new(objectstore::LocalObjectStore::new(root)))
        }
    }
}

/// Resolve on SIGINT (Ctrl-C) or SIGTERM (systemd stop).
async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
