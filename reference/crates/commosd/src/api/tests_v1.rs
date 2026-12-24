//! The `/v1` API as a client sees it, on an in-memory store.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use base64::Engine;
use commos_core::common::{Timestamp, Uuid};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::admin::{AdminAuth, ADMIN_DEV_TENANT};
use super::auth::AuthConfig;
use crate::control::*;
use crate::state::AppState;
use crate::store::{MemStore, Store};

const KEY: &[u8] = b"a key for signing tokens in tests";

fn state() -> AppState {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let signal = crate::relay::RelaySignal::new();
    let (facts, _) = tokio::sync::mpsc::unbounded_channel();
    let media = Arc::new(crate::media::LoopbackMedia::new(facts));
    let limits = policy::PolicyLimits { allow_international: false, max_concurrent_calls: None };
    let routing = routing::Routing::new(store.clone(), media, signal.clone(), limits, "1");
    let dir = std::env::temp_dir().join(format!("commos-api-{}", Uuid::now_v7()));
    let data = dir.join("data").to_string_lossy().into_owned();
    let data = data.as_str();
    let blob: Arc<dyn crate::objectstore::ObjectStore> = Arc::new(crate::objectstore::LocalObjectStore::new(&dir));
    let objects = objects::ObjectService::new(blob.clone(), store.clone(), signal.clone());
    let registrations = registrations::RegistrationRegistry::new();
    let recent = crate::introspect::RecentEvents::new();
    let tenant = Uuid::parse(ADMIN_DEV_TENANT).unwrap();
    let (s, g) = (|| store.clone(), || signal.clone());
    AppState {
        exchange: None,
        messaging: messaging::MessagingService::new(s(), g()),
        realtime: realtime::RealtimeService::new(s(), g()),
        queues: queue::QueueService::new(s(), g()),
        ringing: ringing::RingingService::new(s(), g()),
        call_flows: callflow::CallFlowService::new(s(), g()),
        ivrs: ivr::IvrService::new(s(), g()),
        trunking: trunking::TrunkingService::new(s(), g()),
        provisioning: provisioning::Provisioning::new(s(), g()),
        webhooks: webhooks::WebhookService::new(s(), g()),
        recordings: recordings::RecordingService::new(objects.clone(), blob, s(), g()),
        voicemails: voicemail::VoicemailService::new(objects.clone(), s(), g()),
        objects,
        metrics: crate::metrics::Metrics::new(),
        agents: agents::AgentRegistry::new(s(), g()),
        auth: AuthConfig { jwt_secret: Some(KEY.to_vec()), dev_tokens: true },
        admin: AdminAuth::new(Some("secret".into())),
        media_ip: "127.0.0.1".parse().unwrap(),
        sip_port: 5060,
        dial_tables: Arc::new(dialtable::DialTables::new(s())),
        ntp_server: None,
        timezone: None,
        phone_admin_password: None,
        provision_dir: String::new(),
        storage_location: String::new(),
        identities: identities::Identities::new(s(), routing.clone(), b"pins"),
        keys: keys::Keys::new(s()),
        audit: audit::Audit::new(s(), routing.clone()),
        automations: automations::Automations::new(s(), routing.clone(), None),
        phones: phones::Phones::new(s(), routing.clone(), registrations.clone()),
        refresher: refresh::Refresher::new(s(), registrations.clone(), None, "127.0.0.1".parse().unwrap(), Default::default()),
        door: Default::default(),
        certificates: certificates::Certificates::new(data, tenant, vec!["pbx.example".into()], None, s(), routing.clone()),
        backups: backup::Backups::new(
            backup::Settings {
                data_dir: data.into(),
                dir: format!("{data}/backups").into(),
                config: None,
                password: None,
                keep: 7,
                recordings: false,
            },
            s(),
            tenant,
        ),
        restart: Default::default(),
        settings: crate::control::settings::Settings::over(&format!("data_dir: \"{data}\"\nhttps_listen: null"), &mut Vec::new()).unwrap().1,
        server_name: None,
        phone_encryption: false,
        sips_port: None,
        https_port: Some(8443),
        secret_refs: Arc::new([("admin password".into(), "env://NOT_THERE".into())]),
        registrations,
        routing,
        bus: crate::bus::EventBus::new(recent.clone()),
        recent,
        ready: Default::default(),
        started_at: Timestamp::now(),
        store,
    }
}

#[derive(Clone)]
struct Client {
    app: Router,
    token: String,
    /// The organisation an administrator is looking after, if not their own.
    acts_for: Option<String>,
}

impl Client {
    /// Somebody logged in as the administrator.
    async fn admin(st: &AppState) -> Client {
        let c = Client { app: super::router(st.clone()), token: String::new(), acts_for: None };
        let (status, said) = c.send(Method::POST, "/admin/login", Some(json!({"password": "secret"}))).await;
        assert_eq!(status, StatusCode::OK);
        let token = format!("admin:{}", said["token"].as_str().unwrap().trim_start_matches("admin:"));
        Client { token, ..c }
    }

    /// The holder of a signed token that names `user`, or nobody.
    fn token(st: &AppState, user: Option<&str>) -> Client {
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let exp = Timestamp::now().into_offset().unix_timestamp() + 600;
        let claims = json!({"sub": user, "tenant_id": ADMIN_DEV_TENANT, "exp": exp});
        let signed = format!("{}.{}", b64(br#"{"alg":"HS256","typ":"JWT"}"#), b64(claims.to_string().as_bytes()));
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(KEY).unwrap();
        mac.update(signed.as_bytes());
        let token = format!("{signed}.{}", b64(&mac.finalize().into_bytes()));
        Client { app: super::router(st.clone()), token, acts_for: None }
    }

    async fn raw(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(path).header("authorization", format!("Bearer {}", self.token));
        if let Some(org) = &self.acts_for {
            req = req.header(super::admin::ACT_FOR, org);
        }
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        let mut req = req.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string()))).unwrap();
        req.extensions_mut().insert(ConnectInfo::<SocketAddr>("127.0.0.1:9".parse().unwrap()));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        (resp.status(), to_bytes(resp.into_body(), 1 << 24).await.unwrap().to_vec())
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, body) = self.raw(method, path, body).await;
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, said) = self.send(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {said}");
        said
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, said) = self.send(Method::POST, path, Some(body)).await;
        assert!(status.is_success(), "{path}: {status} {said}");
        said
    }

    async fn status(&self, method: Method, path: &str, body: Option<Value>) -> u16 {
        self.send(method, path, body).await.0.as_u16()
    }
}

fn id(v: &Value) -> &str {
    v["id"].as_str().unwrap()
}

#[tokio::test]
async fn a_user_can_do_what_they_have_been_given() {
    let st = state();
    let admin = Client::admin(&st).await;
    let user = admin.post("/v1/users", json!({"display_name": "Ada"})).await;
    let user = id(&user);
    let ada = Client::token(&st, Some(user));
    let new = || Some(json!({"key": "x.y"}));
    // Not active yet.
    assert_eq!(ada.status(Method::POST, "/v1/capabilities", new()).await, 403);
    admin.post(&format!("/v1/users/{user}:activate"), json!({})).await;
    assert_eq!(ada.status(Method::POST, "/v1/capabilities", new()).await, 403);
    assert_eq!(ada.status(Method::GET, "/v1/audit", None).await, 403);
    assert_eq!(ada.status(Method::GET, "/v1/extensions", None).await, 200);
    // Nor can they help themselves to it.
    let grant = format!("/v1/users/{user}:grant");
    assert_eq!(ada.status(Method::POST, &grant, Some(json!({"capability": "iam.manage"}))).await, 403);

    admin.post(&grant, json!({"capability": "iam.manage"})).await;
    assert_eq!(ada.status(Method::POST, "/v1/capabilities", new()).await, 201);
    assert_eq!(ada.status(Method::POST, "/v1/departments", Some(json!({"name": "X"}))).await, 403);
    admin.post(&format!("/v1/users/{user}:revoke"), json!({"capability": "iam.manage"})).await;
    assert_eq!(ada.status(Method::POST, "/v1/capabilities", new()).await, 403);

    // A token without a user is a tenant's, which was never an administrator's here.
    let service = Client::token(&st, None);
    assert_eq!(service.status(Method::POST, "/v1/capabilities", new()).await, 401);
    assert_eq!(service.status(Method::GET, "/v1/extensions", None).await, 200);
}

#[tokio::test]
async fn whoever_checks_in_is_on_the_phone() {
    let st = state();
    let admin = Client::admin(&st).await;
    let ext = admin.post("/v1/extensions", json!({"number": "101", "destination_ref": "sip:101", "label": "Room 101"})).await;
    let mut e = st.store.get_extension(Uuid::parse(ADMIN_DEV_TENANT).unwrap(), Uuid::parse(id(&ext)).unwrap()).await.unwrap().unwrap();
    e.mac = Some("000413a11fa7".into());
    e.base.touch();
    st.store.commit(crate::store::Tx { extensions: vec![e], ..Default::default() }).await.unwrap();
    let phone = || async {
        let (_, file) = admin.raw(Method::GET, "/provision/snomD345-000413A11FA7.htm", None).await;
        String::from_utf8(file).unwrap()
    };
    assert!(phone().await.contains(">Room 101</user_idle_text>"));

    // By the room's number, in the way the contract writes it.
    let said = admin.post("/v1/extensions/101:check-in", json!({"name": " Ms\nRao ", "display": "Welcome, Ms Rao"})).await;
    assert_eq!((&said["occupant"]["name"], &said["progress"], &said["online"]), (&json!("Ms Rao"), &json!("OFFLINE"), &json!(false)));
    let file = phone().await;
    assert!(file.contains(">Welcome, Ms Rao</user_idle_text>") && file.contains(">Ms Rao</user_realname>"));
    // It was only waiting for that.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(admin.get("/v1/extensions/101/phone").await["progress"], "UPDATED");
    // Guests are not in other people's phonebook.
    let (_, book) = admin.raw(Method::GET, "/provision/phonebook.xml", None).await;
    let book = String::from_utf8(book).unwrap();
    assert!(book.contains("Room 101") && !book.contains("Rao"));

    // The next one does not get a room that is taken, but a name can be put right.
    let who = json!({"name": "Mr Bo", "listed": true});
    assert_eq!(admin.status(Method::POST, "/v1/extensions/101/check-in", Some(who.clone())).await, 409);
    admin.post(&format!("/v1/extensions/{}/check-in", id(&ext)), json!({"name": "Mr Bo", "listed": true, "replace": true})).await;
    let (_, book) = admin.raw(Method::GET, "/provision/phonebook.xml", None).await;
    assert!(String::from_utf8(book).unwrap().contains("Mr Bo"));

    let out = admin.post("/v1/extensions/101/check-out", json!({})).await;
    assert_eq!(out["progress"], "OFFLINE");
    assert!(phone().await.contains(">Room 101</user_idle_text>"));
    assert!(admin.get("/v1/extensions/101/phone").await.get("occupant").is_none());
    assert_eq!(admin.status(Method::POST, "/v1/extensions/999/check-in", Some(who.clone())).await, 404);
    assert_eq!(admin.status(Method::POST, "/v1/extensions/101/check-in", Some(json!({"name": " "}))).await, 400);

    // The front desk may do this without being able to change numbers.
    let user = admin.post("/v1/users", json!({"display_name": "Front desk"})).await;
    let desk = Client::token(&st, Some(id(&user)));
    assert_eq!(desk.status(Method::POST, "/v1/extensions/101/check-in", Some(who.clone())).await, 403);
    admin.post(&format!("/v1/users/{}/grant", id(&user)), json!({"capability": "desks.manage"})).await;
    assert_eq!(desk.status(Method::POST, "/v1/extensions/101/check-in", Some(who)).await, 200);
    assert_eq!(desk.status(Method::DELETE, &format!("/v1/extensions/{}", id(&ext)), None).await, 403);
}

#[tokio::test]
async fn a_key_may_do_what_it_was_given_and_no_more() {
    let st = state();
    let admin = Client::admin(&st).await;
    let ext = admin.post("/v1/extensions", json!({"number": "101", "destination_ref": "sip:101", "label": "Room 101"})).await;
    for bad in [json!({"name": "", "capabilities": []}), json!({"name": "x", "capabilities": ["iam.manage"]}), json!({"name": "x", "capabilities": ["system.manage"]})] {
        assert_eq!(admin.status(Method::POST, "/v1/api-keys", Some(bad)).await, 400);
    }
    let made = admin.post("/v1/api-keys", json!({"name": "Bookings", "capabilities": ["desks.manage"]})).await;
    assert!(made.get("hash").is_none());
    let key = Client { token: made["key"].as_str().unwrap().into(), ..admin.clone() };

    assert_eq!(key.post("/v1/extensions/101:check-in", json!({"name": "Ms Rao"})).await["occupant"]["name"], "Ms Rao");
    assert_eq!(key.get("/v1/extensions").await["items"].as_array().unwrap().len(), 1);
    for (m, path) in [
        (Method::GET, "/v1/voicemails"), (Method::GET, "/v1/calls"), (Method::GET, "/v1/events"), (Method::GET, "/v1/api-keys"), (Method::GET, "/v1/config"),
        (Method::GET, "/v1/users"), (Method::GET, "/v1/backups"), (Method::GET, "/v1/settings"), (Method::GET, "/v1/conferences"),
    ] {
        assert_eq!(key.status(m, path, None).await, 403, "{path}");
    }
    assert_eq!(key.status(Method::DELETE, &format!("/v1/extensions/{}", id(&ext)), None).await, 403);
    // It is for one organisation, whatever the request says.
    let elsewhere = Client { acts_for: Some(Uuid::now_v7().to_string()), ..key.clone() };
    assert_eq!(elsewhere.get("/v1/extensions").await["items"].as_array().unwrap().len(), 1);
    // The console is not the API.
    assert_eq!(key.status(Method::GET, "/dashboard", None).await, 401);
    assert_eq!(key.status(Method::GET, "/admin/whoami", None).await, 401);

    // What it did is on record under its name, and it can be seen to be in use.
    let log = admin.get("/v1/audit?cursor=newest").await;
    assert!(log["items"].as_array().unwrap().iter().any(|d| d["action"] == "extensions.check-in" && d["actor_ref"] == "key:Bookings@127.0.0.1"), "{log}");
    let all = admin.get("/v1/api-keys").await;
    assert!(all["items"][0]["last_used_at"].is_string() && all["items"][0].get("hash").is_none() && !all.to_string().contains("cmos_"));

    // Even everything a key can be given does not make more keys.
    let all = admin.post("/v1/api-keys", json!({"name": "All", "capabilities": keys::CAPABILITIES})).await;
    let all = Client { token: all["key"].as_str().unwrap().into(), ..admin.clone() };
    assert_eq!(all.status(Method::POST, "/v1/api-keys", Some(json!({"name": "x", "capabilities": []}))).await, 403);
    assert_eq!(all.status(Method::POST, "/v1/ring-groups", Some(json!({"label": "Desk", "strategy": "RING_ALL", "members": ["sip:101"], "ring_seconds": 20}))).await, 201);

    assert_eq!(admin.status(Method::DELETE, &format!("/v1/api-keys/{}", id(&made)), None).await, 204);
    assert_eq!(key.status(Method::GET, "/v1/extensions", None).await, 401);
}

/// Ask `/mcp` for something, with this key.
async fn mcp(c: &Client, method: &str, params: Value) -> Value {
    let (status, said) = c.send(Method::POST, "/mcp", Some(json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))).await;
    assert_eq!((status, &said["id"]), (StatusCode::OK, &json!(7)), "{said}");
    said
}

/// What a tool says, and whether that is that it failed.
async fn tool(c: &Client, name: &str, arguments: Value) -> (bool, Value) {
    let said = mcp(c, "tools/call", json!({"name": name, "arguments": arguments})).await["result"].take();
    let text = said["content"][0]["text"].as_str().unwrap().to_string();
    (said["isError"] == true, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

#[tokio::test]
async fn an_assistant_uses_the_phone_system() {
    let st = state();
    let admin = Client::admin(&st).await;
    for (n, name) in [("101", "Room 101"), ("102", "Room 102")] {
        admin.post("/v1/extensions", json!({"number": n, "destination_ref": format!("sip:{n}"), "label": name})).await;
    }
    let with = |name: &'static str, caps: Value| {
        let admin = admin.clone();
        async move {
            let made = admin.post("/v1/api-keys", json!({"name": name, "capabilities": caps})).await;
            Client { token: made["key"].as_str().unwrap().into(), ..admin }
        }
    };
    let desk = with("Desk", json!(["desks.manage"])).await;
    let hello = mcp(&desk, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}})).await;
    assert_eq!((&hello["result"]["protocolVersion"], &hello["result"]["serverInfo"]["name"]), (&json!("2025-06-18"), &json!("commos")));
    assert_eq!(desk.status(Method::POST, "/mcp", Some(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))).await, 202);
    let names = |v: Value| v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names(mcp(&desk, "tools/list", json!({})).await), ["list_phones", "list_destinations", "phone_status", "check_in", "check_out"]);

    let (failed, said) = tool(&desk, "check_in", json!({"number": "101", "name": "Ms Rao", "display": "Welcome, Ms Rao"})).await;
    assert!(!failed && said["occupant"]["display"] == "Welcome, Ms Rao", "{said}");
    let (failed, said) = tool(&desk, "check_in", json!({"number": "101", "name": "Mr Bo"})).await;
    assert!(failed && said.as_str().unwrap().contains("checked in"), "{said}");
    let (_, said) = tool(&desk, "list_phones", json!({"find": "rao"})).await;
    assert_eq!((said["phones"].as_array().unwrap().len(), &said["phones"][0]["number"]), (1, &json!("101")));
    assert!(tool(&desk, "check_in", json!({"number": "101"})).await.0, "no name");
    assert!(tool(&desk, "check_in", json!({"number": "101", "name": "x", "room": 1})).await.0, "something it does not take");
    assert!(tool(&desk, "current_calls", json!({})).await.0, "not allowed");
    assert!(!tool(&desk, "check_out", json!({"number": "101"})).await.0);
    let log = admin.get("/v1/audit?cursor=newest").await;
    assert!(log["items"].as_array().unwrap().iter().any(|d| d["action"] == "extensions.check-out" && d["actor_ref"] == "key:Desk@127.0.0.1"));

    let calls = with("Calls", json!(["calls.view", "calls.originate", "calls.control", "voicemail.view"])).await;
    let (failed, made) = tool(&calls, "place_call", json!({"from": "101", "to": "102"})).await;
    assert!(!failed && made["from"] == "101" && made["to"] == "102", "{made}");
    assert_eq!(tool(&calls, "current_calls", json!({})).await.1["calls"][0]["call_id"], made["call_id"]);
    assert!(!tool(&calls, "hang_up", json!({"call_id": made["call_id"]})).await.0);
    assert_eq!(tool(&calls, "current_calls", json!({})).await.1["calls"], json!([]));
    let (_, past) = tool(&calls, "call_history", json!({"number": "102"})).await;
    assert_eq!((past["calls"].as_array().unwrap().len(), &past["calls"][0]["call_id"]), (1, &made["call_id"]));
    assert_eq!(tool(&calls, "call_history", json!({"number": "103"})).await.1["calls"], json!([]));
    assert_eq!(tool(&calls, "call_history", json!({"since": "2199-01-01T00:00:00Z"})).await.1["calls"], json!([]));
    assert!(tool(&calls, "place_call", json!({"from": "101", "to": "999"})).await.1.as_str().unwrap().contains("no extension 999"));
    assert_eq!(tool(&calls, "list_voicemails", json!({})).await.1["voicemails"], json!([]));

    let boss = with("Boss", json!(["numbering.manage", "routing.manage"])).await;
    let (failed, said) = tool(&boss, "call_api", json!({"method": "POST", "path": "/ring-groups", "body": {"label": "Desk", "strategy": "RING_ALL", "members": ["sip:101"], "ring_seconds": 20}})).await;
    assert!(!failed, "{said}");
    let (_, there) = tool(&boss, "list_destinations", json!({})).await;
    let group = format!("ringgroup:{}", id(&said));
    assert_eq!(there["destinations"][0], json!({"kind": "group", "name": "Desk", "to": group}));
    assert!(!tool(&boss, "set_forwarding", json!({"number": "101", "when": "busy", "to": group})).await.0);
    assert!(!tool(&boss, "set_forwarding", json!({"number": "101", "when": "BUSY", "to": "102"})).await.0);
    let all = admin.get("/v1/forwardings").await;
    assert_eq!((all["items"].as_array().unwrap().len(), &all["items"][0]["targets"]), (1, &json!(["sip:102"])));
    assert!(!tool(&boss, "set_forwarding", json!({"number": "101", "when": "BUSY"})).await.0);
    assert_eq!(admin.get("/v1/forwardings").await["items"], json!([]));
    assert!(!tool(&boss, "set_do_not_disturb", json!({"number": "102", "on": true})).await.0);
    assert!(tool(&boss, "describe_api", json!({})).await.1.to_string().contains("POST /ring-groups"));
    assert!(tool(&boss, "describe_api", json!({"path": "/extensions/{id}:check-in"})).await.1["about"]["post"].is_object());
    assert!(tool(&boss, "call_api", json!({"method": "GET", "path": "/api-keys"})).await.0);

    // Without a key, it says where to get one.
    let nobody = Client { token: format!("tenant:{ADMIN_DEV_TENANT}"), ..admin.clone() };
    assert_eq!(nobody.status(Method::POST, "/mcp", Some(json!({}))).await, 401);
    assert_eq!(desk.status(Method::GET, "/mcp", None).await, 405);
}

#[tokio::test]
async fn a_program_asks_for_a_key_by_itself() {
    let st = state();
    let admin = Client::admin(&st).await;
    let send = |method: Method, path: String, form: Option<&'static str>, body: Vec<u8>| {
        let app = admin.app.clone();
        async move {
            let mut req = Request::builder().method(method).uri(path).header("host", "pbx.example").extension(ConnectInfo::<SocketAddr>("127.0.0.1:9".parse().unwrap()));
            if let Some(t) = form {
                req = req.header("content-type", t);
            }
            app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap()
        }
    };
    let read = |r: axum::response::Response| async move { serde_json::from_slice::<Value>(&to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap() };
    let resp = send(Method::POST, "/mcp".into(), None, vec![]).await;
    assert_eq!(resp.status(), 401);
    let how = resp.headers()["www-authenticate"].to_str().unwrap().to_string();
    assert_eq!(how, "Bearer resource_metadata=\"http://pbx.example/.well-known/oauth-protected-resource/mcp\"");
    let about = read(send(Method::GET, "/.well-known/oauth-protected-resource/mcp".into(), None, vec![]).await).await;
    assert_eq!((&about["resource"], &about["authorization_servers"][0]), (&json!("http://pbx.example/mcp"), &json!("http://pbx.example")));

    let json_ = Some("application/json");
    let reg = |uri: &str| json!({"client_name": "Claude", "redirect_uris": [uri]}).to_string().into_bytes();
    assert_eq!(send(Method::POST, "/oauth/register".into(), json_, reg("http://evil.example/")).await.status(), 400);
    let client = read(send(Method::POST, "/oauth/register".into(), json_, reg("http://localhost/cb")).await).await["client_id"].as_str().unwrap().to_string();

    let (verifier, challenge) = ("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    let ask = |uri: &str| format!("/oauth/authorize?response_type=code&client_id={client}&redirect_uri={uri}&code_challenge={challenge}&code_challenge_method=S256&state=x%26y");
    // The port may be another each time; the address may not.
    let resp = send(Method::GET, ask("http://localhost:4000/cb"), None, vec![]).await;
    assert!(resp.headers()["location"].to_str().unwrap().starts_with("/dashboard#allow?client_id="));
    assert_eq!(send(Method::GET, ask("https://evil.example/cb"), None, vec![]).await.status(), 400);
    let plain = ask("http://localhost:4000/cb").replace("S256", "plain");
    let resp = send(Method::GET, plain, None, vec![]).await;
    assert!(resp.headers()["location"].to_str().unwrap().starts_with("http://localhost:4000/cb?error=invalid_request&state=x%26y"));

    let mut d = json!({"client_id": client, "redirect_uri": "http://localhost:4000/cb", "code_challenge": challenge, "state": "x&y"});
    let nobody = Client { token: String::new(), ..admin.clone() };
    assert_eq!(nobody.status(Method::POST, "/v1/api-keys/allow", Some(d.clone())).await, 401);
    let q = format!("client_id={client}&redirect_uri=http://localhost:4000/cb&code_challenge={challenge}&state=x%26y");
    assert_eq!(admin.get(&format!("/v1/api-keys/allow?{q}")).await, json!({"asks": "Claude", "to": "localhost:4000"}));
    d["capabilities"] = json!(["iam.manage"]);
    assert_eq!(admin.status(Method::POST, "/v1/api-keys/allow", Some(d.clone())).await, 400);
    d["capabilities"] = json!(["calls.view"]);
    let go = admin.post("/v1/api-keys/allow", d.clone()).await["go"].as_str().unwrap().to_string();
    let code = go.strip_prefix("http://localhost:4000/cb?code=").unwrap().split('&').next().unwrap().to_string();
    assert!(go.contains("&state=x%26y&iss="));

    let form = Some("application/x-www-form-urlencoded");
    let body = format!("grant_type=authorization_code&code={code}&client_id={client}&redirect_uri=http%3A%2F%2Flocalhost%3A4000%2Fcb&code_verifier={verifier}");
    let got = read(send(Method::POST, "/oauth/token".into(), form, body.clone().into_bytes()).await).await;
    assert_eq!(got["token_type"], "Bearer", "{got}");
    assert_eq!(send(Method::POST, "/oauth/token".into(), form, body.into_bytes()).await.status(), 400, "once only");
    let claude = Client { token: got["access_token"].as_str().unwrap().into(), ..admin.clone() };
    assert_eq!(tool(&claude, "current_calls", json!({})).await.1["calls"], json!([]));
    assert_eq!(admin.get("/v1/api-keys").await["items"][0]["name"], "Claude");

    d["refuse"] = json!(true);
    assert!(admin.post("/v1/api-keys/allow", d).await["go"].as_str().unwrap().contains("error=access_denied"));
}

#[tokio::test]
async fn changes_are_on_record_and_the_record_cannot_be_altered_unnoticed() {
    let st = state();
    let admin = Client::admin(&st).await;
    let d = admin.post("/v1/departments", json!({"name": "Sales"})).await;
    let path = format!("/v1/departments/{}", id(&d));
    assert_eq!(admin.status(Method::PATCH, &path, Some(json!({"name": "Marketing"}))).await, 200);
    assert_eq!(admin.status(Method::PATCH, &path, Some(json!({"name": " "}))).await, 400);
    assert_eq!(admin.status(Method::DELETE, &path, None).await, 204);
    let log = admin.get("/v1/audit").await;
    let actions: Vec<&str> = log["items"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert_eq!(actions, ["admin.login", "departments.create", "departments.change", "departments.delete"]);
    let change = &log["items"][2];
    assert_eq!(change["target_ref"], format!("departments/{}", id(&d)));
    assert_eq!((&change["target_name"], &change["after_ref"]), (&json!("Marketing"), &json!("version 1")));
    assert_eq!(change["actor_ref"], "admin@127.0.0.1");
    assert_eq!(admin.get("/v1/audit/check").await, json!({"entries": 4, "intact": true, "broken_at": null}));

    // Somebody gets at the database, and has themselves left out of it.
    let tenant = Uuid::parse(ADMIN_DEV_TENANT).unwrap();
    st.store.delete_document("audit", tenant, Uuid::parse(id(change)).unwrap()).await.unwrap();
    let check = admin.get("/v1/audit/check").await;
    assert_eq!((&check["intact"], &check["broken_at"]), (&json!(false), &log["items"][3]["id"]));
}

#[tokio::test]
async fn pins() {
    let st = state();
    let admin = Client::admin(&st).await;
    let mut users = Vec::new();
    for name in ["Ada", "Ben"] {
        let u = id(&admin.post("/v1/users", json!({"display_name": name})).await).to_string();
        admin.post(&format!("/v1/users/{u}/activate"), json!({})).await;
        users.push(u);
    }
    let set = |i: usize, pin: &str| (format!("/v1/users/{}/pin", users[i]), Some(json!({"pin": pin})));
    let mut codes = Vec::new();
    for (i, pin) in [(0, "12"), (0, "1234"), (1, "1234"), (1, "5678"), (0, "4321"), (1, "1234")] {
        let (path, body) = set(i, pin);
        codes.push(admin.status(Method::PUT, &path, body).await);
    }
    assert_eq!(codes, [400, 204, 409, 204, 204, 204], "a PIN is one person's, and free again once given up");
    let prove = |pin: &str| Some(json!({"method": "PIN", "credential": pin}));
    let (status, who) = admin.send(Method::POST, "/v1/identities:authenticate", prove("1234")).await;
    assert_eq!((status.as_u16(), who["user_id"].as_str().unwrap()), (201, users[1].as_str()));
    // Not when they are gone, and not by trying them all.
    admin.post(&format!("/v1/users/{}:suspend", users[1]), json!({})).await;
    for _ in 0..5 {
        assert_eq!(admin.status(Method::POST, "/v1/identities:authenticate", prove("1234")).await, 401);
    }
    assert_eq!(admin.status(Method::POST, "/v1/identities:authenticate", prove("4321")).await, 429);
}

#[tokio::test]
async fn work_for_others_goes_one_way() {
    let st = state();
    let c = Client::admin(&st).await;
    let job = c.post("/v1/ai/jobs", json!({"kind": "TRANSCRIBE"})).await;
    let path = format!("/v1/ai/jobs/{}", id(&job));
    let to = |s: &str| Some(json!({"status": s}));
    assert_eq!(c.status(Method::PATCH, &path, to("RUNNING")).await, 200);
    assert_eq!(c.status(Method::PATCH, &path, to("QUEUED")).await, 409);
    assert_eq!(c.status(Method::PATCH, &path, to("COMPLETED")).await, 200);
    assert_eq!(c.status(Method::POST, &format!("{path}:cancel"), Some(json!({}))).await, 409);
}

#[tokio::test]
async fn messages_and_what_they_are_in() {
    let st = state();
    let c = Client::admin(&st).await;
    let channel = c.post("/v1/channels", json!({"kind": "INTERNAL", "name": "a"})).await;
    let m = c.post("/v1/messages", json!({"channel_id": id(&channel), "sender_ref": "u", "body": "hello"})).await;
    let path = format!("/v1/messages/{}", id(&m));
    let (status, read) = c.send(Method::PATCH, &path, Some(json!({"state": "READ"}))).await;
    assert_eq!((status.as_u16(), &read["state"]), (200, &json!("READ")), "{read}");
    assert_eq!(c.status(Method::PATCH, &path, Some(json!({"state": "SENT"}))).await, 409);
    assert_eq!(c.status(Method::PATCH, &path, Some(json!({"channel_id": id(&m)}))).await, 400);
    assert_eq!(c.status(Method::DELETE, &path, None).await, 204);
    assert!(c.get(&path).await.get("body").is_none());
    let path = format!("/v1/channels/{}", id(&channel));
    assert_eq!(c.status(Method::DELETE, &path, None).await, 204);
    assert_eq!(c.get(&path).await["state"], "ARCHIVED");
}

#[tokio::test]
async fn exports_secrets_and_the_organisation() {
    let st = state();
    let c = Client::admin(&st).await;
    let org = c.get("/v1/organisations").await;
    assert_eq!(id(&org["items"][0]), ADMIN_DEV_TENANT);
    let path = format!("/v1/organisations/{ADMIN_DEV_TENANT}");
    let (status, org) = c.send(Method::PATCH, &path, Some(json!({"name": "Hotel"}))).await;
    assert_eq!((status.as_u16(), &org["name"]), (200, &json!("Hotel")));

    let tenant = Uuid::parse(ADMIN_DEV_TENANT).unwrap();
    let out = commos_core::entities::call::Direction::Outbound;
    st.routing.create_call(tenant, out, "sip:200@x", "sip:=1+1@x", false).await.unwrap();
    let ready = c.post("/v1/billing/exports", json!({})).await;
    let path = format!("/v1/objects/{}/content", ready["object_id"].as_str().unwrap());
    let csv = String::from_utf8(c.raw(Method::GET, &path, None).await.1).unwrap();
    assert_eq!(csv.lines().count(), 2, "{csv}");
    assert!(csv.contains(",OUTBOUND,200,'=1+1,"), "{csv}");
    let later = c.post("/v1/billing/exports", json!({"from": "2999-01-01T00:00:00Z"})).await;
    let path = format!("/v1/objects/{}/content", later["object_id"].as_str().unwrap());
    assert_eq!(c.raw(Method::GET, &path, None).await.1.iter().filter(|b| **b == b'\n').count(), 1);

    assert_eq!(c.status(Method::POST, "/v1/secrets", Some(json!({"name": "x", "secret_ref": "hunter2"}))).await, 400);
    c.post("/v1/secrets", json!({"name": "x", "secret_ref": "env://NOT_THERE"})).await;
    let secrets = c.get("/v1/secrets").await;
    assert_eq!(secrets["items"].as_array().unwrap().len(), 2);
    assert_eq!(secrets["items"][1]["available"], false);
}

#[tokio::test]
async fn an_automation_that_could_not_work_is_refused() {
    let st = state();
    let c = Client::admin(&st).await;
    let email = json!({"trigger": {"event": "RegistrationLost"}, "action": {"kind": "email", "to": "a@b.c"}});
    assert_eq!(c.status(Method::POST, "/v1/automations", Some(email)).await, 400, "there is no mail server");
    let job = json!({"trigger": {"event": "RecordingStored"}, "action": {"kind": "ai_job", "job": "TRANSCRIBE"}});
    c.post("/v1/automations", job).await;

    // And one that can does.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(st.automations.clone().run(st.bus.clone(), stopped));
    tokio::task::yield_now().await;
    st.bus.publish(Arc::new(json!({"id": Uuid::now_v7(), "type": "RecordingStored", "tenant_id": ADMIN_DEV_TENANT, "data": {}})));
    let mut jobs = 0;
    for _ in 0..100 {
        jobs = c.get("/v1/ai/jobs").await["items"].as_array().unwrap().len();
        if jobs > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(jobs, 1);
    drop(stop);
}

#[tokio::test]
async fn several_organisations_on_one_box() {
    let st = state();
    let admin = Client::admin(&st).await;
    let new = |name: &str, slug: &str, domain: &str| json!({"name": name, "slug": slug, "settings": {"sip_domain": domain}});
    let acme = admin.post("/v1/organisations", new("Acme", "acme", "acme.example")).await;
    assert_eq!(acme["id"], acme["tenant_id"]);
    for (body, status) in [
        (new("Other", "acme", "other.example"), 409),
        (new("Other", "other", "ACME.example"), 409),
        (new("Other", "other", "10.0.0.1"), 400),
        (new("Other", "not a name", "other.example"), 400),
    ] {
        assert_eq!(admin.status(Method::POST, "/v1/organisations", Some(body.clone())).await, status, "{body}");
    }
    assert_eq!(admin.get("/v1/organisations").await["items"].as_array().unwrap().len(), 2);

    let path = format!("/v1/organisations/{}", id(&acme));
    assert_eq!(admin.status(Method::PATCH, &path, Some(json!({"name": "Acme Ltd"}))).await, 200);
    assert_eq!(admin.status(Method::PATCH, &format!("/v1/organisations/{}", Uuid::now_v7()), Some(json!({"name": "X"}))).await, 404);

    // What one has, the other does not see.
    let there = Client { acts_for: Some(id(&acme).into()), ..admin.clone() };
    there.post("/v1/departments", json!({"name": "Sales"})).await;
    assert_eq!(there.get("/v1/departments").await["items"].as_array().unwrap().len(), 1);
    assert!(admin.get("/v1/departments").await["items"].as_array().unwrap().is_empty());

    // Nor can somebody without the box's password pretend.
    let user = admin.post("/v1/users", json!({"display_name": "Ada"})).await;
    admin.post(&format!("/v1/users/{}:activate", id(&user)), json!({})).await;
    for capability in ["iam.manage", "system.manage"] {
        admin.post(&format!("/v1/users/{}:grant", id(&user)), json!({"capability": capability})).await;
    }
    let ada = Client { acts_for: Some(id(&acme).into()), ..Client::token(&st, Some(id(&user))) };
    assert!(ada.get("/v1/departments").await["items"].as_array().unwrap().is_empty());
    assert_eq!(ada.get("/v1/organisations").await["items"].as_array().unwrap().len(), 1);
    for path in ["/v1/backups", "/v1/blocked-addresses"] {
        assert_eq!(ada.status(Method::GET, path, None).await, 403, "{path}");
    }
    assert_eq!(ada.status(Method::POST, "/v1/organisations", Some(new("X", "x", "x.example"))).await, 403);

    assert_eq!(admin.status(Method::DELETE, &format!("/v1/organisations/{ADMIN_DEV_TENANT}"), None).await, 400);
    assert_eq!(admin.status(Method::DELETE, &path, None).await, 204);
    assert_eq!(admin.status(Method::DELETE, &path, None).await, 404);
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn certificates_come_and_go() {
    let st = state();
    let admin = Client::admin(&st).await;
    assert_eq!(admin.status(Method::GET, "/v1/certificates/authority", None).await, 404);
    let c = admin.post("/v1/certificates", json!({"subject": "door.example", "days": 90})).await;
    assert_eq!((&c["names"], &c["state"]), (&json!(["door.example"]), &json!("ACTIVE")));
    let key = c["key_ref"].as_str().unwrap().strip_prefix("file://").unwrap().to_string();
    assert!(std::fs::read_to_string(&key).unwrap().contains("PRIVATE KEY"));
    assert!(!c.to_string().contains("PRIVATE KEY"));
    let (status, pem) = admin.raw(Method::GET, "/v1/certificates/authority", None).await;
    assert!(status.is_success() && pem.starts_with(b"-----BEGIN CERTIFICATE"));

    let path = format!("/v1/certificates/{}", id(&c));
    let renewed = admin.post(&format!("{path}:renew"), json!({})).await;
    assert_ne!(renewed["serial"], c["serial"]);
    let revoked = admin.post(&format!("{path}:revoke"), json!({"reason": "lost"})).await;
    assert_eq!(revoked["state"], "REVOKED");
    assert!(!std::path::Path::new(&key).exists());
    assert_eq!(admin.status(Method::POST, &format!("{path}:renew"), Some(json!({}))).await, 400);
    assert_eq!(admin.status(Method::POST, "/v1/certificates", Some(json!({"subject": "a b", "names": ["a b"]}))).await, 400);
}

#[tokio::test]
async fn blocked_addresses_can_be_let_back_in() {
    let st = state();
    let admin = Client::admin(&st).await;
    let who = "203.0.113.9".parse().unwrap();
    for _ in 0..10 {
        assert!(st.door.may_speak(who));
        st.door.wrong(who);
    }
    assert!(!st.door.may_speak(who));
    assert_eq!(admin.get("/v1/blocked-addresses").await["items"][0]["address"], "203.0.113.9");
    assert_eq!(admin.status(Method::DELETE, "/v1/blocked-addresses/203.0.113.9", None).await, 204);
    assert_eq!(admin.status(Method::DELETE, "/v1/blocked-addresses/203.0.113.9", None).await, 404);
    assert!(st.door.may_speak(who));

    // This one keeps nothing on disk.
    assert_eq!(admin.status(Method::POST, "/v1/backups", None).await, 409);
}

#[tokio::test]
async fn setting_up_phones_again_adds_to_what_there_is() {
    let st = state();
    let admin = Client::admin(&st).await;
    let first = json!({"environment": "office", "devices": 2, "series_start": "100", "auto_bind": false});
    let (_, made) = admin.send(Method::POST, "/v1/onboarding/apply", Some(first)).await;
    assert_eq!((&made["extensions"], &made["devices_created"]), (&json!(["100", "101"]), &json!(0)));

    // Once more: 100 is left alone, 101 gets a phone and a name, 102 is new, and 300 is outside the series.
    let phone = |mac: &str, number: &str, name: &str| json!({"mac": mac, "number": number, "display_name": name});
    let more = json!({"environment": "office", "devices": 3, "series_start": "100", "auto_bind": false,
        "bindings": [phone("00:15:65:00:00:01", "101", "Asha"), phone("00:15:65:00:00:02", "300", "Ben")]});
    let (_, made) = admin.send(Method::POST, "/v1/onboarding/apply", Some(more)).await;
    assert_eq!((&made["extensions"], &made["devices_created"]), (&json!(["102", "300"]), &json!(2)));
    let all = admin.get("/v1/extensions?limit=100").await;
    let mut all: Vec<_> = all["items"].as_array().unwrap().iter().map(|e| (e["number"].as_str().unwrap(), e["mac"].as_str(), e["label"].as_str())).collect();
    all.sort();
    let (one, two) = (Some("001565000001"), Some("001565000002"));
    assert_eq!(all, [("100", None, None), ("101", one, Some("Asha")), ("102", None, None), ("300", two, Some("Ben"))]);
}

#[tokio::test]
async fn settings_are_changed_by_whoever_runs_the_box() {
    let st = state();
    let admin = Client::admin(&st).await;
    let all = admin.get("/v1/settings").await;
    assert_eq!(all["settings"]["no_answer_rings"], json!({"value": 5, "otherwise": 5, "default": 5, "from": "default"}));
    assert_eq!((&all["restart_needed"], &all["found"]["emergency"]["44"]), (&json!(false), &json!(["999", "112"])));

    // Only looked at.
    let change = json!({"set": {"no_answer_rings": 7, "admin_password": "much better"}});
    assert_eq!(admin.status(Method::POST, "/v1/settings/check", Some(change)).await, 204);
    assert_eq!(admin.get("/v1/settings").await["restart_needed"], false);
    // All or nothing, and it says what is wrong.
    let bad = json!({"set": {"no_answer_rings": 7, "on_decline": "shout"}});
    let (status, said) = admin.send(Method::PATCH, "/v1/settings", Some(bad)).await;
    assert_eq!(status, 400);
    assert!(said["detail"].as_str().unwrap().starts_with("on_decline: "), "{said}");

    let change = json!({"set": {"no_answer_rings": 7, "admin_password": "much better"}});
    let (status, all) = admin.send(Method::PATCH, "/v1/settings", Some(change)).await;
    assert_eq!((status, &all["settings"]["no_answer_rings"]["value"], &all["restart_needed"]), (StatusCode::OK, &json!(7), &json!(true)));
    let log = admin.get("/v1/audit?limit=100").await;
    let entry = log["items"].as_array().unwrap().iter().find(|d| d["action"] == "settings.change").unwrap();
    assert_eq!(entry["target_name"], "admin_password, no_answer_rings");
    assert!(!format!("{log}{all}").contains("much better"));

    // With nobody on the phone it is at once.
    let (_, r) = admin.send(Method::POST, "/v1/settings/apply", Some(json!({"when": "quiet"}))).await;
    assert_eq!(r, json!({"restarting": true, "waiting": false}));
    tokio::time::timeout(std::time::Duration::from_secs(5), st.restart.requested()).await.unwrap();

    // An organisation on the box has no say, nor has a user without the capability.
    let org = admin.post("/v1/organisations", json!({"name": "Acme", "slug": "acme"})).await;
    let user = admin.post("/v1/users", json!({"display_name": "Ada"})).await;
    let theirs = Client { token: format!("tenant:{}", id(&org)), ..admin.clone() };
    let ada = Client::token(&st, Some(id(&user)));
    for who in [theirs, ada] {
        assert!([401, 403].contains(&who.status(Method::GET, "/v1/settings", None).await));
        assert!([401, 403].contains(&who.status(Method::PATCH, "/v1/settings", Some(json!({"set": {}}))).await));
    }
}
