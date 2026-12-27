use super::OUTBOUND_DRAIN_TIMEOUT;
use super::listener::{ListenerOptions, Listening, RequestScheme, gate::admit};
use crate::health_readiness::shutdown_state::ShutdownState;
use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::middleware::from_fn_with_state;
use betterlite_http::proxy::ProxiedClient;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use hyper_util::service::TowerToHyperService;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::{either::Either, task::TaskTracker};
use tower::Layer as _;
use tower::ServiceExt as _;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(1);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(100);
pub(super) const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

async fn accept_connection(listener: &TcpListener) -> Option<(TcpStream, SocketAddr)> {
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

fn reap_connections(connections: &mut JoinSet<()>) {
    while let Some(result) = connections.try_join_next() {
        if let Err(error) = result {
            tracing::error!(error = ?error, "HTTP connection task stopped");
        }
    }
}

async fn drain_connections(connections: &mut JoinSet<()>, graceful: GracefulShutdown) {
    if timeout(CONNECTION_DRAIN_TIMEOUT, async {
        graceful.shutdown().await;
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

pub(super) async fn serve_until_stopped(
    listener: TcpListener,
    application: Router,
    listening: Listening,
    stopping: &AtomicBool,
    shutdown: &ShutdownState,
) {
    let graceful = GracefulShutdown::new();
    let mut connections = JoinSet::new();
    while !stopping.load(Ordering::Acquire) {
        reap_connections(&mut connections);
        if let Some(limit) = listening.limit_reached() {
            tracing::info!("Maximum request limit of {limit} exceeded. Terminating process.");
            stopping.store(true, Ordering::Release);
            shutdown.start_shutdown();
            break;
        }
        let Some((stream, remote)) = accept_connection(&listener).await else {
            continue;
        };
        let Ok(slot) = Arc::clone(&listening.gate.slots).try_acquire_owned() else {
            tracing::warn!(address = ?remote, "HTTP connection limit reached");
            continue;
        };
        let connection = serve_connection(
            listening.clone(),
            application.clone(),
            stream,
            remote,
            graceful.watcher(),
        );
        connections.spawn(async move {
            let _slot = slot;
            connection.await;
        });
    }
    drop(listener);
    drain_connections(&mut connections, graceful).await;
}

pub(super) fn configure_connection_builder(options: &ListenerOptions) -> Builder<TokioExecutor> {
    let mut builder = Builder::new(TokioExecutor::new()).http1_only();
    let mut http1 = builder.http1();
    http1.timer(TokioTimer::new());
    let keep_alive = options.keep_alive_seconds > 0;
    let timeout = if keep_alive {
        // Hyper adds the duration to Instant::now(), so cap extreme values before that addition can overflow.
        let seconds = u32::try_from(options.keep_alive_seconds).unwrap_or(u32::MAX);
        Duration::from_secs(u64::from(seconds))
    } else {
        HEADER_READ_TIMEOUT
    };
    http1.header_read_timeout(timeout);
    http1.keep_alive(keep_alive);
    // The upgrade driver ignores http1_only, so refuse HTTP/2 streams and expire idle peers.
    builder
        .http2()
        .max_concurrent_streams(0_u32)
        .timer(TokioTimer::new())
        .keep_alive_interval(timeout)
        .keep_alive_timeout(HEADER_READ_TIMEOUT);
    builder
}

pub(super) async fn serve_connection(
    listening: Listening,
    application: Router,
    stream: TcpStream,
    remote: SocketAddr,
    watcher: Watcher,
) {
    // One transport type lets Hyper compile the HTTP service and shutdown watcher once.
    let (scheme, transport) = if let Some(acceptor) = listening.tls {
        match timeout(Duration::from_secs(60), acceptor.accept(stream)).await {
            Ok(Ok(secured)) => (RequestScheme::Https, Either::Right(secured)),
            Ok(Err(error)) => {
                tracing::debug!(address = ?remote, error = ?error, "TLS handshake failed");
                return;
            }
            Err(error) => {
                tracing::debug!(address = ?remote, error = ?error, "TLS handshake timed out");
                return;
            }
        }
    } else {
        (RequestScheme::Http, Either::Left(stream))
    };
    let peer = Extension(ConnectInfo(remote)).layer(application);
    let gated = from_fn_with_state(listening.gate, admit).layer(peer);
    let service = gated.map_request(|request: Request<Incoming>| request.map(Body::new));
    // boxed so hyper does not build its HTTP/1 and HTTP/2 machinery for the whole middleware type
    let handler = TowerToHyperService::new(Extension(scheme).layer(service).boxed_clone());
    let connection = listening
        .builder
        .serve_connection_with_upgrades(TokioIo::new(transport), handler);
    if let Err(error) = watcher.watch(connection).await {
        tracing::debug!(address = ?remote, error = ?error, "HTTP connection stopped");
    }
}

pub(super) struct Bound<'host> {
    pub(super) host: &'host str,
    pub(super) socket: TcpListener,
    pub(super) listening: Listening,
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
