# TODO — CommOS roadmap

Parked work to be picked up in separate threads. Keep this as a backlog, not a spec — each item
graduates to a proper spec/ADR + branch when started.

## Feature-parity roadmap (vs FreePBX / small-office PBX)

Positioning: CommOS now covers the classic small-office PBX feature surface: every item of the original
top ten below has landed. The FreePBX **module / AGI / dialplan ecosystem is a deliberate non-goal**
(spec N-1/N-4) — not a gap to close. What is left is under *Still open*.

| # | Gap | Size | Why |
|---|-----|------|-----|
| 1 | ~~**Ring groups**~~ ✅ | M | **Done (2026-07).** Entity + store + `/v1/ring-groups` API + SIP execution, including **true simultaneous ring-all fork** — parallel INVITEs raced on one task, first 2xx wins, losers get a SIP `CANCEL` (and a `BYE` on fork glare). Hunt strategies + follow-me exact. |
| 2 | ~~**Time conditions / business hours / holidays**~~ ✅ | M | **Done.** Published `CallFlow` graphs run (`control/flow.rs`: `HOURS`, `CALLER`, `PLAY`, `GOTO`), reached as `callflow:<id>`; opening hours are edited in the dashboard. |
| 3 | ~~**Conferences (N-way mixer)**~~ ✅ | L | **Done.** Rooms with their own number and PIN, mixed in G.711 (`sip/mix.rs`, `sip/conference.rs`), managed in the dashboard and at `/v1/conferences`. |
| 4 | ~~**Attended/blind transfer + B2BUA**~~ ✅ | L | **Done.** One task per call (`sip/server/call.rs`), a proper dialog per party, `REFER` with and without `Replaces`, transfer over the API. |
| 5 | ~~**Music on hold**~~ ✅ | S/M | **Done.** `sip/moh.rs`; heard by whoever is held, by either side, parked or queueing, in G.711 and G.722. |
| 6 | ~~**Voicemail-to-email**~~ ✅ | S | **Done (2026-07).** Pure-Rust SMTP client (`control/smtp.rs`) + `VoicemailReceived` dispatcher + `smtp:` config (mailbox→email map, μ-law→WAV attachment). |
| 7 | ~~**Call forwarding / Follow-me**~~ ✅ | M | **Done (2026-07).** `Forwarding` entity (ALWAYS/BUSY/NO_ANSWER/UNAVAILABLE + ordered follow-me targets) + `/v1/forwardings` API + SIP execution via the ring planner. |
| 8 | ~~**More feature codes**~~ ✅ | M | **Done.** `*72/*73`, `*90/*91`, `*92/*93` forwarding, `*78/*79` do not disturb, `*69` call back (`sip/server/features.rs`). |
| 9 | ~~**Queue caller experience**~~ ✅ | M | **Done.** Greeting, music, announcements and overflow (`sip/queuewait.rs` policy, `sip/server/queue.rs`). Callers are served in order, told their place, and can ask to be called back. |
| 10 | ~~**WebRTC softphone endpoint**~~ ✅ | L | **Done.** `/phone`, a softphone in a page, over SIP on a WebSocket (`/sip`); ICE-lite and DTLS-SRTP in `sip/webrtc.rs`. |

### Still open

- **To be confirmed on real equipment**: provisioning of Yealink, Grandstream, Snom and Fanvil phones (TLS, a public certificate with `server_name`, outbound proxy,
  phonebook, voicemail and line keys; the last two makes from their makers' documents alone), busy lamps, intercom auto-answer, a carrier over TLS, browsers other than
  Chromium, and PostgreSQL under load.
- **SRTP for desk phones needs TLS signalling**, by design: the key travels in it. Browsers agree on keys
  themselves.
- **Certificates from a public authority** (ACME) are not requested; give CommOS one, or accept its own.
  Client certificates and revocation lists are not checked.
- **Several boxes as one**: phones and live calls are known only to the box they are on, so sharing a PostgreSQL
  database shares settings and history, not calls.
- **Backups** hold the SQLite database, settings, secrets and local files, not PostgreSQL, S3 or a separate
  `recordings_dir`.
- **Early media in G.722**. **Queue call-backs** are forgotten if the box restarts before they are made.
- **Trickle ICE, video and Opus** for browsers. Calls use G.722 (HD) or G.711, which desk phones have too.
- **OIDC / SSO, WebAuthn**: only passwords, tokens and PINs. **Plugins** can be registered but not run.
- **Reports**: call records can be listed and downloaded as CSV; there is no charting.
- **Check-out** keeps the room's call records, which billing needs. A phone that was to show a new name when CommOS
  itself restarted is not asked again: it shows it when it next fetches its settings.
- **Assistants on the web** (claude.ai and the like) reach `/mcp` only over HTTPS with a public name and a certificate
  from a public authority. MCP answers requests; it does not push events, for which there are webhooks and `/v1/events`.

- **Docker**: calls need the host's network (audio uses a port per party, chosen as calls come), so phones do
  not work with Docker Desktop on a Mac or Windows. No 32-bit ARM image.

## PHONE_OPERATIONS — desk-phone operations

Supported: transfer (blind and attended, `REFER`), busy lamps and message counts (`SUBSCRIBE`: `dialog`,
`message-summary`), parking (`*70`, `*701`–`*709`), pickup (`*8`, `**<ext>`), intercom (`*80<ext>`), announcements to a group (`*81<group>`),
conference rooms, a
phonebook served to Yealink, Grandstream, Snom and Fanvil phones, forwarding, do-not-disturb and call-back codes.

Not yet:
- **Shared line appearance (SCA)**.
- **Hold, park and transfer once a third person has been added** to a call from the dashboard: they can only
  add more people or leave. (Phones can also mix three-way calls themselves.)
- **On Fanvil phones**, keys that show who is busy and encryption have to be set on the phone: Fanvil has not
  published how a file says "BLF", and gives two different numbers for TLS.
- **Time zones on Snom and Fanvil phones** have codes of their own; `api/provision/zones.rs` has those that are
  known to be right. For others the log says so, and the zone is set on the phone.
- **People who leave** stay in a Snom's own phonebook until it is reset, as replacing it would also delete what
  its user put there.
- **Grandstream voicemail key** is provisioned as `P33`, the phonebook as `P330`–`P332`. Not yet
  confirmed on a real phone.

## Performance & scale (Raspberry Pi 4 / 4 GB target)

Audio between two parties is relayed as it is, without transcoding or allocating per packet; every call is
one task; setup runs across all cores and looks numbers up in a cache, not the database. Encrypting costs
the most per packet: the Pi 4 has no AES instructions (a Pi 5 does, and they are found at run time).

- **Not measured on a Pi yet.** Use a SIPp scenario that rings a few seconds before answering, and watch
  per-core CPU, open files and setup time. Two sockets per call; both service units allow 65536 files.
- **Syscalls**: one `recv_from`/`send_to` per 20 ms packet per direction. `recvmmsg`/`sendmmsg` would
  amortise it — only worth it targeting the high hundreds of calls.
- **`panic = "abort"`** keeps the binary small, and makes any panic end every call until systemd restarts it.

## Deliberate non-goals (for reference — do NOT treat as gaps)

- No FreeSWITCH/Asterisk config front-end; no raw SIP/SDP/codec exposure by default (N-1, N-5).
- No bug-for-bug dialplan compatibility; the module/AGI ecosystem is out of scope (N-4).
- No bundled LLM/ASR/TTS — AI is an external event consumer (N-2).
- No mandatory Kubernetes/broker/cloud — single binary + SQLite/Postgres; HA is scale-out (N-3).
