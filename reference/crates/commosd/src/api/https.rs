//! The same API and dashboard over HTTPS.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tower::Service;

/// How long somebody who has connected gets to agree on encryption, and to ask for something.
const PATIENCE: Duration = Duration::from_secs(20);

pub async fn serve(bind: SocketAddr, encrypt: tokio_rustls::TlsAcceptor, router: Router) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(addr = %bind, "serving the API and dashboard over HTTPS");
    // The same way `axum::serve` tells the handlers who is asking.
    let router = router.layer(axum::Extension(super::keys::Encrypted));
    let mut service = router.into_make_service_with_connect_info::<SocketAddr>();
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = tcp.set_nodelay(true);
        let Ok(router) = service.call(peer).await;
        let encrypt = encrypt.clone();
        tokio::spawn(async move {
            let Ok(Ok(stream)) = tokio::time::timeout(PATIENCE, encrypt.accept(tcp)).await else {
                return tracing::debug!(%peer, "no encrypted connection could be agreed on");
            };
            let done = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(PATIENCE)
                .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
                .with_upgrades()
                .await;
            if let Err(e) = done {
                tracing::debug!(error = %e, %peer, "HTTPS connection ended");
            }
        });
    }
}
