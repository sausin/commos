//! SIP over connections (RFC 3261 §18): TCP, and TLS over it.
//!
//! A connection has no message boundaries and a reply must return on it, so the byte stream is
//! framed with [`StreamFramer`] and answered through a [`Responder::Stream`]. From there on a message
//! is handled exactly as a UDP datagram is. Connections come from phones, and are made to carriers
//! that ask for them ([`super::server`]'s `flow_to`).

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Semaphore};

use super::server::Exchange;
use super::transport::{Frame, Responder, StreamFramer, Wire};
use crate::tls::Stream;

/// How many bytes to read per system call. A SIP message is small; this does not bound its size.
const READ_CHUNK: usize = 4096;
/// How many messages can wait to be written to one connection.
const WRITER_QUEUE: usize = 32;
/// How many connections to have at once, so that a flood of them cannot use up every file handle and
/// take calls down with it.
const MAX_CONNECTIONS: usize = 4096;
/// How long somebody who has connected gets to say anything.
const FIRST_WORD: Duration = Duration::from_secs(20);

/// Encrypts connections that are accepted. `None` leaves them as they are.
#[cfg(feature = "tls")]
pub type Encrypt = Option<tokio_rustls::TlsAcceptor>;
#[cfg(not(feature = "tls"))]
pub type Encrypt = Option<std::convert::Infallible>;

/// Accept phones' connections on `bind`, forever. Returns only if it cannot be listened on.
pub async fn listen(exchange: Arc<Exchange>, bind: SocketAddr, encrypt: Encrypt) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    let wire = if encrypt.is_some() { Wire::Tls } else { Wire::Tcp };
    tracing::info!(addr = %bind, ?wire, "SIP signalling listening");
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = room.clone().acquire_owned().await.expect("never closed");
        let (tcp, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "SIP connection not accepted; continuing");
                // Out of file handles, most likely. Trying again at once would only spin.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        if !exchange.door.may_enter(peer.ip()) {
            continue;
        }
        let (exchange, encrypt) = (exchange.clone(), encrypt.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Ok(stream)) = tokio::time::timeout(FIRST_WORD, accept(tcp, encrypt)).await else {
                return tracing::debug!(%peer, "no encrypted connection could be agreed on");
            };
            let (tx, rx) = mpsc::channel(WRITER_QUEUE);
            let flow = Responder::Stream { tx, peer, wire };
            converse(stream, rx, Some(FIRST_WORD), |m| {
                let (exchange, flow) = (exchange.clone(), flow.clone());
                async move { exchange.handle(&flow, &m).await }
            })
            .await;
        });
    }
}

#[cfg(feature = "tls")]
async fn accept(tcp: TcpStream, encrypt: Encrypt) -> std::io::Result<Stream> {
    let _ = tcp.set_nodelay(true);
    Ok(match encrypt {
        Some(a) => Box::new(a.accept(tcp).await?),
        None => Box::new(tcp),
    })
}

#[cfg(not(feature = "tls"))]
async fn accept(tcp: TcpStream, _: Encrypt) -> std::io::Result<Stream> {
    let _ = tcp.set_nodelay(true);
    Ok(Box::new(tcp))
}

/// Connect to `host:port`.
pub async fn connect(client: &crate::tls::Client, addr: SocketAddr, host: &str, wire: Wire) -> std::io::Result<Stream> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    match wire {
        Wire::Tcp => Ok(Box::new(tcp)),
        Wire::Tls => client.connect(tcp, host).await,
        // Only browsers use these, and they call us.
        Wire::Ws | Wire::Wss => Err(std::io::ErrorKind::Unsupported.into()),
    }
}

/// A connection's queue of messages to write.
pub fn queue() -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
    mpsc::channel(WRITER_QUEUE)
}

/// Look after a connection until it ends: write whatever arrives on `out`, and give each message read
/// to `handle`. If nothing has been said within `first`, hang up.
pub async fn converse<F, H>(stream: Stream, mut out: mpsc::Receiver<Vec<u8>>, first: Option<Duration>, mut handle: H)
where
    H: FnMut(Vec<u8>) -> F,
    F: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let writing = tokio::spawn(async move {
        while let Some(bytes) = out.recv().await {
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let mut framer = StreamFramer::new();
    let mut buf = [0u8; READ_CHUNK];
    let mut quiet = first;
    'read: loop {
        let read = reader.read(&mut buf);
        let n = match quiet {
            Some(limit) => match tokio::time::timeout(limit, read).await {
                Ok(n) => n,
                Err(_) => break,
            },
            None => read.await,
        };
        let Ok(n @ 1..) = n else { break };
        framer.push(&buf[..n]);
        // Phones keep a connection open with an empty line now and then, and some want one back.
        loop {
            match framer.next_message() {
                Frame::Message(m) => {
                    quiet = None;
                    // On a task of its own, so that ringing one phone does not keep the next message
                    // on this connection (its CANCEL, say) from being read.
                    tokio::spawn(handle(m));
                }
                Frame::Incomplete => break,
                Frame::Overflow => break 'read,
            }
        }
    }
    // Nothing sent from here on could arrive. That also tells everybody holding this flow.
    writing.abort();
}
