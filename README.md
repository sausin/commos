<div align="center">

# CommOS

**The phone system for your building, on a box you own.**

One small program runs your desk phones, voicemail, menus, queues and outside lines,<br>
with a live switchboard in the browser and a door that apps and AI assistants can use.

[![CI](https://github.com/sausin/commos/actions/workflows/ci.yml/badge.svg)](https://github.com/sausin/commos/actions)

[Get started](#get-started) · [What it does](#what-it-does) · [Hotels and shared desks](#hotels-and-shared-desks) · [AI assistants](#ai-assistants-and-other-programs) · [For developers](#for-developers)

<img src="docs/images/demo.gif" width="830" alt="CommOS in use at a hotel: calls on the live switchboard, a guest checked in so that their name goes to their room's phone, their call to reception put through to the spa with a click, and an assistant checking in another guest and calling their room.">

<sub>A real CommOS, recorded as it runs, with simulated phones. The assistant's lines are its actual requests and answers.</sub>

</div>

## Why you'll like it

- **One program, nothing else to run.** About 15 MB, with its own database. Made for a Raspberry Pi 4 and up.
- **See every call as it happens.** Who is talking to whom, drawn as cords on a switchboard. Hold, park, transfer, or add
  a third person with a click.
- **Phones set themselves up.** CommOS finds them on your network and hands each its number, name and settings.
- **Reception will love it.** Check a guest in, and their name and a welcome go to the phone in their room.
- **Assistants can work with it.** An MCP server is built in, and each assistant may do only what you allow.
- **It explains itself.** "Choose for me" picks sensible settings; "Every option" says what each one does and what we recommend.
- **Yours.** Your box, your recordings, your data. No account, no subscription, no cloud needed.

<div align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/switchboard-dark.png">
  <img src="docs/images/switchboard-light.png" width="830" alt="The switchboard: four calls drawn as cords between the people on them, each with buttons to hold, park, add, transfer and hang up, above a key for every phone.">
</picture>
</div>

## Get started

On Linux, with [Rust](https://rustup.rs) installed:

```bash
git clone https://github.com/sausin/commos && cd commos/reference
sudo scripts/install.sh --build --systemd     # finds your network, writes pbx.yaml, installs a service
```

Without root or systemd, `scripts/install.sh --build --data-dir ./data` prints the command to run it.

<details>
<summary><b>With Docker</b></summary>

On Linux, amd64 or arm64. It needs the host's network, because phones send sound to a port chosen for each call.

```bash
docker build -t commos .                      # from the root of the repository
docker run -d --name commos --restart unless-stopped --network host -v commos:/var/lib/commos commos
docker logs commos                            # says where the dashboard is, and its password
```

It is a small Alpine image, runs without privileges, and keeps everything in the `commos` volume. There is a
[`compose.yaml`](compose.yaml) too. From the next release on, ready-made images are published as
`ghcr.io/sausin/commos`: `latest`, a line of fixes such as `:0.4`, or an exact version such as `:0.4.0`.

</details>

Then:

1. **Open `http://<box-ip>:8080/dashboard`** and sign in with the password the installer showed you.
2. **Choose *Find the phones on your network*.** Say what kind of place it is, look over the phones it found with their numbers
   and names, and let it restart them. You can do this again whenever phones are added.
3. **Call somebody.** Or dial `*43` to hear yourself.

Any other SIP phone or app works too: *Connect*, next to an extension, shows what to enter.

> **Keep it safe.** CommOS is made for your own network. Phones elsewhere always need a password, and the dashboard needs one as
> soon as it is set, which the installer does for you. Turn on encryption (`sips_listen`, `https_listen`) before
> letting phones or people in from the internet.

## What it does

| | |
|---|---|
| **Calls** | Hold, blind and attended transfer, parking, pickup, intercom, three-way calls, conference rooms with a PIN, do not disturb, forwarding and follow-me, HD sound (G.722), music on hold |
| **Answering** | Groups that ring together or in turn, queues that say your place and offer to call back, spoken menus, opening hours and holidays |
| **Voicemail** | On the phone, in the dashboard, or by email with the message attached; the phone's light comes on |
| **Outside lines** | Several carriers, with the next one tried if one fails; limits on who may call where; PINs for outside calls; what each call cost |
| **Phones** | Automatic setup for Yealink, Grandstream, Snom and Fanvil, with a shared phonebook and, except on Fanvil, keys that show who is busy |
| **In the browser** | A full softphone at `/phone`, on a computer or a mobile, with nothing to install |
| **Looking after it** | Nightly backups and restore, call recording, alerts by email, a record of who changed what, several organisations on one box |
| **Encryption** | TLS for phones and carriers, SRTP for sound, HTTPS, and certificates it issues and renews itself |

<div align="center">
<img src="docs/images/mobile.png" width="420" alt="On a mobile: the switchboard with four calls on the left, and the browser softphone with its keypad on the right.">

<sub>The switchboard and the softphone, on a mobile.</sub>
</div>

## Hotels and shared desks

Press *Check in*, type a name, and the room's phone says "Welcome, Ms Rao". When the guest calls, reception sees who it is.
*Check out* takes the name off, deletes their voicemail and ends any forwarding, ready for the next guest. It works
just as well for offices where people sit somewhere else every day.

Your booking system can do it too, by room number:

```bash
curl -X POST http://<box-ip>:8080/v1/extensions/201:check-in -H "Authorization: Bearer $KEY" \
  -H "Content-Type: application/json" -d '{"name": "Ms Rao", "display": "Welcome, Ms Rao"}'
curl -X POST http://<box-ip>:8080/v1/extensions/201:check-out -H "Authorization: Bearer $KEY"
```

`GET /v1/extensions/201/phone` says when the phone shows it. Phones are asked to fetch their settings, and restarted if they do
not; Grandstreams always restart, which takes a minute or two. A phone on a call is left alone until it is over. Guests stay out
of the phonebook unless you send `"listed": true`.

## AI assistants and other programs

*"Check Ms Rao into 201." "Who is on the phone right now?" "Call the kitchen from reception."*

CommOS has a [Model Context Protocol](https://modelcontextprotocol.io) server at `/mcp`, with tools for checking people in and
out, calls, voicemail and forwarding, and for the rest of the API if you allow it. Make a key under *System → Other programs*, then,
in Claude Code for example:

```bash
claude mcp add --transport http commos http://<box-ip>:8080/mcp --header "Authorization: Bearer $KEY"
```

Assistants that support OAuth need no key: they send you to the dashboard, where you see who is asking and choose what
they may do.

- **Only what you allow.** An assistant sees only the tools its key permits. No key can make other keys, or touch settings and backups.
- **On the record.** What a key changes is logged under its name.
- **Gone at once.** Withdraw a key and it stops working.

Assistants on the web, such as claude.ai, must be able to reach the box over HTTPS under a public name, with a certificate they
trust (`https_listen`, or a reverse proxy that passes on `Host` and sets `X-Forwarded-Proto`). Never put plain HTTP on the
internet: keys travel in it.

Not using an assistant? The same keys open the whole REST API, which describes itself at `/v1/openapi.json`. Follow events as they
happen at `/v1/events`, or have them sent to you by webhook.

```bash
AUTH="Authorization: Bearer $KEY"
curl http://<box-ip>:8080/v1/extensions -H "$AUTH"
curl -X POST http://<box-ip>:8080/v1/calls -H "$AUTH" -H "Content-Type: application/json" \
  -d '{"direction": "INTERNAL", "from_ref": "sip:100", "to_ref": "sip:201"}'
```

## Phones

Yealink, Grandstream, Snom and Fanvil phones get a file in their maker's own format: account, name, phonebook, voicemail key, clock,
and, if you set `phone_admin_password`, a locked web page so that nobody retunes them. Point DHCP option 66 at the box and new
phones find it by themselves; the dashboard shows the line to use.

Snom and Fanvil follow their makers' documents and have yet to be confirmed on real phones. If you have one,
[tell us how it went](https://github.com/sausin/commos/issues).

<details>
<summary><b>If the clocks are wrong</b></summary>

**Phone clocks / NTP.** Phones sync time over NTP (which only carries UTC) and apply the
configured `timezone` for local display. On an isolated phone LAN with no Internet they can't
reach public NTP, so they need an *internal* source:

- set `ntp_server:` in `pbx.yaml` to a reachable time server (typically your router), **or**
- leave it unset — phones then sync from the CommOS host itself, which only works **if that host
  runs an NTP service the phones can reach** (e.g. `chrony` with an `allow <phone-subnet>` line).
  `scripts/install.sh` warns when you take this default so you don't end up with wrong clocks.

If a phone shows the wrong time: unset `timezone` shows UTC; an unreachable NTP source shows a
bogus clock. Fix the config, then reboot the phone so it re-provisions.

</details>

<details>
<summary><b>Settings of your own, for one make of phone</b></summary>

**Hardware-specific settings (import hook).** CommOS models the settings every phone needs; for
model-specific extras it doesn't model (LCD backlight, screensaver, ringtones, …), drop a
vendor-native `KEY = VALUE` file at `{data_dir}/provision/<vendor>.cfg` (e.g.
`provision/grandstream.cfg`). Those lines are appended to that vendor's generated config —
including the Grandstream and Snom XML forms — and override CommOS's own values on collision. (Fanvil's file
is made of modules, so `provision/fanvil.cfg` holds whole `<… CONFIG MODULE>` sections, added as they are.) The reliable
way to author one is to configure a single handset via its web UI, export its config, and copy the
lines you want; no code change, and nothing device-specific lives in the repo.

</details>

## Settings

Nearly everything can be set in the dashboard. If you prefer files, `pbx.yaml` holds the system's settings, and
[`pbx.example.yaml`](reference/deploy/pbx.example.yaml) explains each one. Secrets are named there, never written out:

```yaml
media_ip: "192.168.1.10"                          # the address phones send sound to
sips_listen: "0.0.0.0:5061"                       # SIP over TLS
https_listen: "0.0.0.0:8443"                      # the dashboard and browser phone over HTTPS
record_calls: true
recordings_dir: "/mnt/nas/commos"                 # a mounted share; the box's own disk if left out
object_storage: "s3://my-bucket"                  # any S3-compatible service; local files if left out
database_url: { ref_uri: "env://DATABASE_URL" }   # PostgreSQL; the built-in SQLite if left out
```

**A certificate of your own**, such as Let's Encrypt's, protects the phones' settings on their way too: give the box a name
(`server_name`) and [follow these steps](reference/README.md#a-certificate-of-your-own).

**SQLite or PostgreSQL?** SQLite, for nearly everybody: nothing to run, and the nightly backups include it. PostgreSQL is there if you
already have a server; back that up with its own tools.

People, phones and numbers can be kept in Git as well: `GET /v1/config` writes them out, and `POST /v1/config` reads them back in.

## For developers

CommOS is written in Rust around one idea: **voice is just another workload.** Calls, messages, presence and queues share one set of
people, events, storage and permissions.

```
              REST API   ·   Event Stream   ·   Webhooks
            ┌───────────────────────────────────────────┐
            │                API Gateway                 │  bearer auth · tenant scope · Problem Details
            └───────────────────────────────────────────┘
  ── Control plane ─────────────────────────────────────────────────
     Identity · Provisioning · Routing · Call Flows / IVR
     Policy · Billing / Rating · Queues (ACD) · Webhooks
  ── Media plane ─── typed boundary, never shared memory ────────────
     SIP (UDP, TCP, TLS, WebSocket) · RTP / SRTP · DTMF · Prompts · Recording · Voicemail
  ── Transactional outbox  ─────────────────────────────▶  Event Bus
  ── Storage ────────────────────────────────────────────────────────
     SQLite (default)  /  PostgreSQL        Object Storage (local / S3)
```

- **Control decides, media acts.** The control and media planes talk only over a **typed
  interface, never shared memory** — even compiled into one binary — so the media plane can later
  split onto its own node with no control-plane change.
- **No state change without its event.** Every mutation and the event it produces are written in
  the **same transaction** to an outbox, then relayed at-least-once. That is what makes the event
  stream a faithful, replayable record of the platform.

**The contract comes first.** Entities and events are JSON Schema, the API is OpenAPI, and a conformance harness of more than 500
checks says whether an implementation keeps to them.

| Path | What it is |
|------|-----------|
| [`reference/`](reference/) | `commosd`, the program itself, and its [operator's guide](reference/README.md) and [architecture](reference/ARCHITECTURE.md) |
| [`contracts/`](contracts/) | JSON Schema for entities and events, OpenAPI for the API |
| [`conformance/`](conformance/) | The harness: `pip install jsonschema && python3 conformance/run.py` |
| [`spec/`](spec/) | The specification, in 20 volumes |

```bash
cd reference
cargo build --release --bin commosd
cargo test
./target/release/commosd                      # http://localhost:8080/dashboard
```

<details>
<summary><b>What is where in the code</b></summary>

```
commos/
├─ spec/            normative specification (20 volumes) — the prose behind the contracts
├─ contracts/       frozen JSON Schema (entities + events) + OpenAPI (the API)
├─ conformance/     executable conformance harness (run.py + scenarios)
└─ reference/       the commosd reference implementation
   ├─ ARCHITECTURE.md   contributor onboarding: layers, request lifecycles, feature map
   ├─ deploy/           pbx.example.yaml · commosd.service (systemd) · docker-compose.yml (PostgreSQL)
   ├─ scripts/          install.sh (installer) · smoke.sh (call-path smoke test)
   └─ crates/
      ├─ commos-core/   the domain model — pure data types, no I/O, no daemon deps
      │  └─ src/{entities/, events/}   entity structs + event payloads (the shared vocabulary)
      └─ commosd/       the daemon (single binary)
         └─ src/
            ├─ sip/       media plane: SIP, RTP, SRTP, DTMF, codecs, IVR, MoH.
            │             sip/server/ is the B2BUA, split into topic submodules
            ├─ control/   control-plane services: routing, voicemail, ring planning,
            │             trunking, provisioning, onboarding, billing, webhooks, …
            ├─ api/       HTTP handlers (one module per resource, mounted in api/mod.rs)
            ├─ store/     persistence behind the Store trait (sqlite · postgres · mem)
            ├─ main.rs    run() — wires everything together
            ├─ state.rs   AppState — shared handles passed to every handler
            ├─ config.rs  pbx.yaml load/validate + SecretRef resolution
            ├─ bus.rs     in-process event bus
            └─ relay.rs   transactional-outbox → bus relay
```

The four daemon layers — `sip/` (media plane) · `control/` (services) · `api/` (HTTP) · `store/`
(persistence) — sit over the `commos-core` domain model. A feature is a **vertical slice** across
them; see [`reference/ARCHITECTURE.md`](reference/ARCHITECTURE.md) for the layer model, request
lifecycles, and a feature-by-layer map.

</details>

<details>
<summary><b>Releases and architectures</b></summary>

Releases are cut by pushing a `v*` tag; every architecture is built, checksummed, and signed with
a keyless build-provenance attestation, then attached to a GitHub Release. The same tag publishes the
container image `ghcr.io/sausin/commos` for amd64 and arm64: `v0.4.1` becomes `0.4.1`, and also `0.4` and
`latest` unless a newer version has them; a trial version such as `v0.5.0-rc.1` gets only its own name.

| Architecture | libc | Target triple | Typical hardware |
|---|---|---|---|
| amd64 | glibc / musl | `x86_64-unknown-linux-{gnu,musl}` | servers, desktops, containers |
| arm64 | glibc / musl | `aarch64-unknown-linux-{gnu,musl}` | Raspberry Pi 4/5, ARM servers, containers |
| armv7 | glibc | `armv7-unknown-linux-gnueabihf` | Raspberry Pi 2/3, Zero 2 W |

The `musl` builds are fully static — no glibc dependency, run on any Linux of that architecture
out of the box. See [`reference/README.md`](reference/README.md) for the full operator guide
(PostgreSQL, S3 storage, systemd, cross-builds).

</details>

## Where it stands

Everything above is built, and more than 500 automated tests run on every change. The edges, honestly:

- **One box is one phone system.** Several can share a PostgreSQL database's settings and history, but cannot yet put calls through to
  each other's phones.
- **Not measured on a Raspberry Pi yet**, though it is what CommOS is made for.
- **Not there yet:** company single sign-on (OIDC), plugins, video calls, and certificates fetched from a public authority.

[`TODO.md`](TODO.md) has the full list.

## Thanks

The spoken prompts are the [Asterisk Project](https://www.asterisk.org/)'s, by way of Sangoma. CommOS does not contain them: the
installer downloads them for you, and they remain theirs. Without them, voicemail beeps instead.

## Licence

Source-available under the **[O'Saasy License](https://osaasy.dev/)** (see [`LICENSE`](LICENSE)):
self-host, use, modify, and redistribute freely — but don't repackage it as a competing hosted /
managed / SaaS product. See [ADR-0009](spec/019-adrs/README.md) for the rationale.
