# CLAUDE.md — CommOS

Orientation for AI coding sessions. Keep it lean; **update it surgically at the end of a session**
when something structural changes (see the last section).

## What CommOS is

A single-binary, pure-Rust **SIP/PBX + HTTP API** communications platform (`commosd`). Runs on a
small box (Raspberry Pi 4 up), zero external dependencies by default (embedded SQLite + local
object store). Config-as-code via `pbx.yaml`; secrets are always *referenced*, never inline
(CMOS-14-DEP-083).

## Repo layout

- `spec/` — normative volumes (numbered `000`–`019`). The contract; code must conform.
- `contracts/` — frozen API/event/entity contracts.
- `conformance/` — conformance scenarios the implementation must pass.
- `docs/images/` — the README's pictures, taken from a running system with simulated phones.
- `reference/` — **the actual implementation** (a Cargo workspace):
  - `crates/commos-core` — entities, events, common types (the domain model).
  - `crates/commosd` — the daemon: `sip/` (SIP/RTP/media plane), `control/` (control plane),
    `api/` (HTTP handlers), `store/` (SQLite/Postgres/in-mem), `main.rs`, `config.rs`, `state.rs`.
  - `deploy/` — `pbx.example.yaml`, systemd unit, PostgreSQL compose file, `docker-entrypoint.sh`.
  - `scripts/` — `install.sh` (installer), `smoke.sh` (call-path smoke test).

## Build / test / run

All commands run from `reference/`:

- Build: `cargo build --release --bin commosd`  (features `tls` and `s3`, both on by default; it must also
  build with `--no-default-features`)
- Test:  `cargo test --bin commosd`  ·  Lint: `cargo clippy --bin commosd`
- Bench: `cargo run --release --example hotpath [srtp|sip|mix|all] [n]` (finite per-packet workload;
  its checksums must not change across an optimisation)
- Image: `docker build -t commos .` from the repo root (`Dockerfile`, `compose.yaml`), then
  `scripts/image_test.sh commos`. A `v*` tag publishes `ghcr.io/sausin/commos`, named by `scripts/image_tags.sh`
- Run:   `./target/release/commosd --config <pbx.yaml>`  (or `scripts/install.sh --build --systemd`)

The binary's reported version (`--version`, `/metrics`, dashboard) comes from `crates/commosd/build.rs`
via `env!("COMMOS_VERSION")` — `COMMOS_VERSION` env (CI passes the release tag) → `git describe` →
manifest fallback. Do **not** revert these sites to `CARGO_PKG_VERSION` (it is frozen at `0.1.0`).

## Path convention (IMPORTANT — history of path-resolution bugs)

All runtime state hangs off **`data_dir`** (default `.`; the installer sets it, e.g.
`/var/lib/commos`). Resolve paths against it with the `data_dir.trim_end_matches('/')` idiom —
**never** relative to the current working directory:

- `{data_dir}/commos.db` — SQLite (`Config::default_sqlite_path`)
- `{data_dir}/objects` — local object store (recordings, voicemail, exports)
- `{data_dir}/objects/.partial/<node>/<run>/` — recordings in progress (or under `recordings_dir`
  when set and mounted); `{data_dir}/node_id` names `<node>`
- `{data_dir}/secrets/jwt.key`, `pin.key` — auto-generated secrets; `secrets/certificates/` — CommOS's own
  authority and certificate
- `{data_dir}/settings.yaml` — what was chosen in the dashboard, on top of `pbx.yaml` (passwords:
  `secrets/chosen-*`); `phones.json` — who was registered at the last clean stop
- `{data_dir}/backups` — backups (`Config::backup_dir`); `restore/` holds one that is put in place at the
  next start, `before-restore/` what it replaced
- `{data_dir}/sounds/en/*.ulaw` — audio prompts (`Config::sounds_dir`; voicemail greeting +
  `*97` menu). Downloaded from the Asterisk Project by the installer (best-effort; a 404 or dead
  mirror is non-fatal); missing files fall back to a synth beep.
- `{data_dir}/moh/*.ulaw` — music-on-hold loop (`Config::moh_dir`; concatenated sorted). Absent →
  a synthesized tune (`sip/moh.rs`), so hold is never silent.
- `{data_dir}/display_name.txt` — optional (`Config::display_name_file`): the display name a
  called phone shows for CommOS-placed calls (1 line = static, N lines = random per call; absent
  → "commos"). Read per call.

Config file itself is found via `default_config_path()` in `main.rs` (`$COMMOS_CONFIG`, then
`./pbx.yaml`, `/etc/commos/pbx.yaml`, `/var/lib/commos/pbx.yaml`).

## Key subsystems → files

- **SIP signalling** — `sip/server/` is the B2BUA. `exchange.rs` receives every message (UDP, or a
  connection from `sip/stream.rs` or `api/webphone.rs`) and passes it to the `SipServer` of the organisation
  it is for. Each message is handled on its own task. `invite.rs` + `dialog.rs` + `uac.rs` are the protocol;
  `call.rs` is **one task per call**, driven by an inbox of `Event`s; `party.rs` is one side of it;
  `dial.rs` rings phones and trunks (all at once, first answer wins); `routing.rs` decides where a number
  leads; the rest is a file per feature (`transfer`, `together` (a third person), `parking`, `lamps`, `queue`, `conference`, `features`,
  `voicemail`, `menu`, `trunks`). A decline (`486`/`600`/`603`) is not a no-answer: see `on_decline`.
  IMPORTANT (history of bugs): every request CommOS originates must carry a reachable `Via`, from
  `SipServer::via(flow, branch)`: requests leave from the shared SIP socket (or the connection), and the
  answer comes back there. This depends on a correct `media_ip` (the installer picks the phone-LAN NIC on
  multi-homed hosts).
- **Audio** — `sip/leg.rs` (`LegMedia`: one party's socket, SRTP and learned address; outlives whatever uses
  it), `sip/rtp.rs` (relay between two, hold, recording `Tape`), `sip/ivr.rs` (prompts, DTMF, record),
  `sip/mix.rs` + `sip/conference.rs`, `sip/moh.rs`, `g711.rs`/`g722.rs`, `srtp.rs`/`sdes.rs`,
  `sip/webrtc.rs` (browsers: ICE-lite, DTLS-SRTP). The per-packet path must not allocate or block.
- **Encryption** — `tls.rs` (client and server side, issuing certificates), `control/certificates.rs`,
  `sip/door.rs` (keeps out addresses that guess passwords or flood). Never add
  `target-feature=+aes` for arm64: a Pi 4 has no AES instructions.
- **Control plane** — `control/routing.rs` (Call state machine, driven by `MediaFact`s + CDRs),
  `control/dialtable.rs` (cached lookup of what a number means, per tenant; invalidated by every `/v1`
  change), `control/dest.rs` (`extension:`, `ringgroup:`, `callflow:`… references), `control/flow.rs` (runs
  call flows), `control/ringplan.rs` (pure `DialPlan` builder), `control/rules.rs` (who may call whom),
  `control/housekeeping.rs` (hourly rounds), `control/backup.rs` (backup, restore in `main.rs` at start).
- **Settings** — `control/settings.rs` puts dashboard choices over `pbx.yaml` at start (never rewriting it, and
  ignoring them rather than failing to boot). A new option needs a line in its `KNOWN` and an entry, with
  explanation and recommendation, in `STEPS` of `api/settings.js`. Both come into force by a restart.
- **API** — `api/guard.rs` holds the table of capabilities each route needs, and audits changes. Simple
  entities are declared with `documents!` (`commos-core/src/entities/document.rs`) and served by
  `api/documents.rs`; their events with `events!`. `api/dashboard.{html,js}` is the dashboard, with `now.js`
  (the switchboard, which touches only what changed), `settings.js` and `setup.js` (finding phones, `/onboarding`);
  `api/webphone.{html,js}` is the browser phone. Self-contained, no build step.
- **Look** — `api/look/look.css`, inlined in every page, has the typeface, colours and parts. Rules: colour is for
  lamps only and always comes with a shape and a word; filled green means busy; on a panel use the same variables,
  which `.band` redefines; nothing on the switchboard may move by itself under the pointer.
- **Other programs** — `control/keys.rs` (API keys, stored as a hash) + `api/keys.rs` (`/v1/api-keys`, and OAuth for programs that
  ask by themselves; somebody answers in the dashboard at `#allow`). `api/mcp.rs` is `/mcp`: each tool makes requests to our own `/v1`
  with the caller's key, so permissions and the activity log stay in `guard.rs`. A new `/v1` read must be placed in
  `guard::key_needs`, or keys need `org.manage` for it; a new address belongs in the OpenAPI contract, which assistants read.
- **Check-in** — `Extension.occupant`, `POST /v1/extensions/{id or number}:check-in` / `:check-out` (`api/directory.rs`).
  `control/refresh.rs` has a phone fetch its settings (`check-sync`), and restarts it if it does not; Grandstreams restart at once.
- **Voicemail-to-email** — `control/smtp.rs` (hand-rolled pure-Rust SMTP submission client, like
  `webhook_delivery.rs`) + `control/voicemail_email.rs` (a `VoicemailReceived` bus subscriber that
  resolves the mailbox → `smtp.mailboxes` recipient and emails a WAV). Config: `smtp:` section.
- **Call recording** — `recorder.rs` (per-call chunks → bounded queue → one writer thread → spool
  file; the relay never blocks on storage, and dropping the last `Recorder` finishes the file) +
  `control/recordings.rs` (moves it to object storage or `recordings_dir`, indexes it, retries;
  deletes old ones only if `recordings_keep_days` is set). `audio.rs` names the stored codec and adds
  the WAV header on download.
- **Provisioning** — `api/provision.rs` (per-vendor phone configs: Yealink/Grandstream/generic, and `provision/{snom,fanvil,zones}.rs`; use only names
  the maker has published, and leave Grandstream's as they are, which work,
  incl. TLS, phonebook, NTP + timezone, voicemail Message-key code `*97`, Grandstream TR-069 off (`P1409=0`, kills
  the "CPE connection failed" warning), and optional web-UI lockdown via `phone_admin_password`
  SecretRef — Yealink `static.security.user_password`, Grandstream `P2`). `sip/reboot.rs` restarts a
  *registered* phone (`check-sync` NOTIFY, `POST /v1/onboarding/reboot-extension`);
  `control/onboarding.rs::reboot_phones` is for freshly-found IPs.
- **State / wiring** — `state.rs` (`AppState`), `main.rs` (`run()` wires everything).

## Conventions

- Secrets referenced, never inline (`SecretRef`, CMOS-14-DEP-083).
- Media stored as-is (no transcoding on the storage path); G.711 μ-law is the storage codec.
- Encryption belongs to the leg (`LegMedia`), so everything a party hears or says is encrypted alike.
  SDES keys are accepted and offered only over encrypted signalling.
- Voicemail time is measured in **rings** (`no_answer_rings`, ~6 s each) for operators.

## Maintenance (do this at the end of each session)

Update this file **surgically**: amend only what structurally changed — a new subsystem, a moved
or new `{data_dir}` path, a new build/test command, a renamed key file. Keep it lean: do **not**
restate the specs, log session history, or enumerate every file. If nothing structural changed,
leave it alone.
