use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::CONNECTION;
use axum::http::{HeaderValue, Response, StatusCode};
use betterlite_http::proxy::ProxiedClient;
use hyper::server::conn::http1::Builder;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::Layer as _;
use tower_http::set_header::SetResponseHeaderLayer;

use super::OUTBOUND_DRAIN_TIMEOUT;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(1);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn accept_connection(listener: &TcpListener) -> Option<(TcpStream, SocketAddr)> {
    match timeout(ACCEPT_POLL_INTERVAL, listener.accept()).await {
        Ok(Ok(connection)) => Some(connection),
        Ok(Err(error)) => {
            tracing::error!(error = ?error, "HTTP accept failed");
            sleep(ACCEPT_POLL_INTERVAL).await;
            None
        }
        Err(_) => None,
    }
}

pub(super) async fn drain_connections(connections: &mut JoinSet<()>) {
    if timeout(CONNECTION_DRAIN_TIMEOUT, async {
        while let Some(result) = connections.join_next().await {
            if let Err(error) = result {
                tracing::error!(error = ?error, "HTTP connection task stopped during shutdown");
            }
        }
    })
    .await
    .is_err()
    {
        tracing::warn!("HTTP connection drain timed out");
        connections.shutdown().await;
    }
}

pub(crate) fn configure_connection_builder() -> Builder {
    let mut builder = Builder::new();
    builder.timer(TokioTimer::new());
    builder.header_read_timeout(HEADER_READ_TIMEOUT);
    builder
}

// hyper's keep-alive switch would mark the 101 close too, so this header ends every other response's connection
pub(crate) async fn serve_connection(
    builder: Builder,
    application: Router,
    stream: TcpStream,
    remote_address: SocketAddr,
) {
    let with_peer = Extension(ConnectInfo(remote_address)).layer(application);
    let closing = SetResponseHeaderLayer::overriding(CONNECTION, |response: &Response<Body>| {
        (response.status() != StatusCode::SWITCHING_PROTOCOLS)
            .then_some(HeaderValue::from_static("close"))
    })
    .layer(with_peer);
    let service = TowerToHyperService::new(closing);
    if let Err(error) = builder
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
    {
        tracing::debug!(address = ?remote_address, error = ?error, "HTTP connection stopped");
    }
}

// the work that outlives the connections: refresh tasks finish first, since they send through the outbound client
pub(crate) struct Background {
    pub(crate) outbound: ProxiedClient,
    pub(crate) tasks: TaskTracker,
}

impl Background {
    pub(super) async fn drain(self) {
        self.tasks.close();
        self.tasks.wait().await;
        if let Err(error) = self.outbound.drain(OUTBOUND_DRAIN_TIMEOUT).await {
            tracing::warn!(error = %error, "outbound requests did not finish before shutdown");
        }
    }
}
