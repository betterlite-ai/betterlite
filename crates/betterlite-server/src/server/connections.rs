use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::middleware::from_fn_with_state;
use betterlite_http::proxy::ProxiedClient;
use futures_util::future::{Either, select};
use hyper::body::Incoming;
use hyper::server::conn::http1::Builder;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::Layer as _;
use tower::ServiceExt as _;

use super::listener::gate::{Opened, admit};
use super::listener::{Listening, RequestScheme};
use super::{MAX_CONNECTIONS, OUTBOUND_DRAIN_TIMEOUT};
use crate::health_readiness::shutdown_state::ShutdownState;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(1);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(100);
// asyncio's default ssl_handshake_timeout
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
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

// the loop wakes at least every ACCEPT_POLL_INTERVAL, uvicorn's tick, and stops on the flag or the drawn request limit
pub(crate) async fn serve_until_stopped(
    listener: TcpListener,
    application: Router,
    listening: Listening,
    stopping: &AtomicBool,
    shutdown: &ShutdownState,
) {
    let mut connections = JoinSet::new();
    while !stopping.load(Ordering::Acquire) {
        while let Some(result) = connections.try_join_next() {
            if let Err(error) = result {
                tracing::error!(error = ?error, "HTTP connection task stopped");
            }
        }
        if let Some(limit) = listening.limit_reached() {
            tracing::info!("Maximum request limit of {limit} exceeded. Terminating process.");
            stopping.store(true, Ordering::Release);
            shutdown.start_shutdown();
            continue;
        }
        let Some((stream, remote_address)) = accept_connection(&listener).await else {
            continue;
        };
        if connections.len() >= MAX_CONNECTIONS {
            tracing::warn!(address = ?remote_address, "HTTP connection limit reached");
            continue;
        }
        connections.spawn(serve_connection(
            listening.clone(),
            application.clone(),
            stream,
            remote_address,
        ));
    }
    // uvicorn's shutdown: an idle connection closes at once and a busy one after its response
    listening.drain.cancel();
    drain_connections(&mut connections).await;
}

// hyper restarts the header timer each time a kept-alive connection goes idle, so it is the idle timeout too
pub(crate) fn configure_connection_builder(keep_alive: Option<Duration>) -> Builder {
    let mut builder = Builder::new();
    builder.timer(TokioTimer::new());
    builder.header_read_timeout(keep_alive.unwrap_or(HEADER_READ_TIMEOUT));
    builder
}

// a TLS client shakes hands inside its own task, so a slow one holds only its own slot
pub(crate) async fn serve_connection(
    listening: Listening,
    application: Router,
    stream: TcpStream,
    remote_address: SocketAddr,
) {
    let counted = Opened::count(Arc::clone(&listening.gate), stream);
    let Some(acceptor) = &listening.tls else {
        let scheme = RequestScheme::Http;
        serve_transport(&listening, application, counted, remote_address, scheme).await;
        return;
    };
    match timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(counted)).await {
        Ok(Ok(secured)) => {
            let scheme = RequestScheme::Https;
            serve_transport(&listening, application, secured, remote_address, scheme).await;
        }
        Ok(Err(error)) => {
            tracing::debug!(address = ?remote_address, error = ?error, "TLS handshake failed");
        }
        Err(elapsed) => {
            tracing::debug!(address = ?remote_address, error = ?elapsed, "TLS handshake timed out");
        }
    }
}

// the gate sees each request before the application, and a drain asks hyper to end the connection gracefully
async fn serve_transport<Transport>(
    listening: &Listening,
    application: Router,
    transport: Transport,
    remote_address: SocketAddr,
    scheme: RequestScheme,
) where
    Transport: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let tagged = Extension(scheme).layer(application);
    let with_peer = Extension(ConnectInfo(remote_address)).layer(tagged);
    let gated = from_fn_with_state(Arc::clone(&listening.gate), admit).layer(with_peer);
    // axum's middleware takes only its own body type, so hyper's body is wrapped before the gate
    let converted = gated.map_request(|request: Request<Incoming>| request.map(Body::new));
    let service = TowerToHyperService::new(converted);
    let mut connection = pin!(
        listening
            .builder
            .serve_connection(TokioIo::new(transport), service)
            .with_upgrades()
    );
    let served = match select(connection.as_mut(), pin!(listening.drain.cancelled())).await {
        Either::Left((finished, _)) => finished,
        Either::Right(((), mut draining)) => {
            draining.as_mut().graceful_shutdown();
            draining.await
        }
    };
    if let Err(error) = served {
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
