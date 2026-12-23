//! Calling from a web browser: `/phone`, a softphone in a page, and `/sip`, the WebSocket that it (or
//! any other SIP client in a browser) speaks SIP over (RFC 7118).
//!
//! The page holds no secret and gives no access: like any phone, it signs in with an extension's
//! password. A browser only lets it use the microphone if it was loaded over HTTPS, or from the
//! computer itself.

use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::Extension;
use tokio::sync::Semaphore;

use crate::sip::transport::{Responder, Wire};
use crate::sip::{stream, Exchange};
use crate::state::AppState;

/// Marks requests that arrived over HTTPS.
#[derive(Clone, Copy)]
pub struct Encrypted;

/// Largest SIP message accepted. A browser's session descriptions run to several KB.
const MAX_MESSAGE: usize = 64 * 1024;
/// How often to make sure that the browser is still there, which also keeps whatever is in between
/// from closing a connection it thinks is unused.
const EVERY: Duration = Duration::from_secs(25);
/// So that a flood of connections cannot use up every file handle and take calls down with it.
static ROOM: Semaphore = Semaphore::const_new(2048);

/// `GET /phone`
pub async fn page(State(st): State<AppState>) -> impl IntoResponse {
    static PAGE: OnceLock<String> = OnceLock::new();
    let page = PAGE.get_or_init(|| {
        let port = st.https_port.map_or("null".into(), |p| p.to_string());
        let js = include_str!("webphone.js").replacen("__HTTPS_PORT__", &port, 1);
        include_str!("webphone.html").replacen("__LOOK__", super::look::CSS, 1).replacen("__JS__", &js, 1)
    });
    ([(CACHE_CONTROL, "no-cache")], Html(page.as_str()))
}

/// `GET /sip`
pub async fn connect(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    encrypted: Option<Extension<Encrypted>>,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(exchange) = st.exchange.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "telephony is off\n").into_response();
    };
    if !exchange.door.may_enter(peer.ip()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Ok(room) = ROOM.try_acquire() else { return StatusCode::SERVICE_UNAVAILABLE.into_response() };
    let wire = if encrypted.is_some() { Wire::Wss } else { Wire::Ws };
    ws.protocols(["sip"]).max_message_size(MAX_MESSAGE).max_frame_size(MAX_MESSAGE).on_upgrade(move |socket| async move {
        converse(socket, exchange, peer, wire).await;
        drop(room);
    })
}

/// Look after a browser's connection until it ends.
async fn converse(mut ws: WebSocket, exchange: std::sync::Arc<Exchange>, peer: SocketAddr, wire: Wire) {
    let (tx, mut out) = stream::queue();
    let flow = Responder::Stream { tx, peer, wire };
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut quiet = 0;
    loop {
        tokio::select! {
            said = ws.recv() => {
                let Some(Ok(said)) = said else { return };
                quiet = 0;
                let message = match said {
                    Message::Text(t) => t.into_bytes(),
                    Message::Binary(b) => b,
                    Message::Close(_) => return,
                    _ => continue,
                };
                // An empty line only keeps the connection open.
                if message.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let (exchange, flow) = (exchange.clone(), flow.clone());
                tokio::spawn(async move {
                    if let Err(e) = exchange.handle(&flow, &message).await {
                        tracing::debug!(error = %e, "a browser went away before it was answered");
                    }
                });
            }
            Some(bytes) = out.recv() => {
                let message = match String::from_utf8(bytes) {
                    Ok(s) => Message::Text(s),
                    Err(e) => Message::Binary(e.into_bytes()),
                };
                if ws.send(message).await.is_err() {
                    return;
                }
            }
            _ = tick.tick() => {
                quiet += 1;
                if quiet > 3 || ws.send(Message::Ping(Vec::new())).await.is_err() {
                    return;
                }
            }
        }
    }
}
