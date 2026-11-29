pub mod body;
mod routes;
mod tests;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;

use crate::endpoint::ModelEndpoint;
use crate::relay::gateway::{GatewaySend, ProxiedGateway};
use crate::relay::sdk::SdkCalls;
use crate::serve::routes::{AppState, Dispatch, build_app};

pub const HARNESS_ENDPOINT_HOST: &str = "127.0.0.1";
pub const HARNESS_PROCESS_KILL_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("the harness endpoint could not bind its loopback port: {source}")]
    Bind {
        #[source]
        source: io::Error,
    },
    #[error("the harness endpoint could not read the port it bound: {source}")]
    Port {
        #[source]
        source: io::Error,
    },
    #[error("the harness gateway client could not be built: {source}")]
    Client {
        #[source]
        source: HttpError,
    },
    #[error("the harness endpoint server task failed: {source}")]
    Stop {
        #[source]
        source: JoinError,
    },
}

pub struct EndpointServer {
    pub endpoint: Arc<ModelEndpoint>,
    pub port: u16,
    pub url: String,
    shutdown: Option<oneshot::Sender<()>>,
    hard_stop: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

impl EndpointServer {
    pub async fn start(
        endpoint: Arc<ModelEndpoint>,
        gateway: Option<Arc<dyn GatewaySend>>,
        calls: Arc<dyn SdkCalls>,
    ) -> Result<Self, ServeError> {
        let (listener, port, url) = bind().await?;
        let dispatch = match gateway_sender(&endpoint, gateway)? {
            Some(sender) => Dispatch::Gateway(sender),
            None => Dispatch::Sdk(calls),
        };
        let (hard_stop, hard_stop_rx) = watch::channel(false);
        let state = AppState {
            endpoint: Arc::clone(&endpoint),
            dispatch,
            hard_stop: hard_stop_rx,
        };
        let (shutdown, stopped) = oneshot::channel();
        let tasks = serve_task(listener, build_app(state), stopped);
        Ok(Self {
            endpoint,
            port,
            url,
            shutdown: Some(shutdown),
            hard_stop,
            tasks,
        })
    }

    pub async fn stop(&mut self) -> Result<(), ServeError> {
        let Some(shutdown) = self.shutdown.take() else {
            return Ok(());
        };
        let _sent = shutdown.send(());
        match timeout(HARNESS_PROCESS_KILL_GRACE, self.tasks.join_next()).await {
            Ok(Some(Err(source))) => Err(ServeError::Stop { source }),
            Ok(Some(Ok(())) | None) => Ok(()),
            Err(_elapsed) => {
                let _stopped = self.hard_stop.send(true);
                self.tasks.shutdown().await;
                Ok(())
            }
        }
    }
}

impl Drop for EndpointServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _sent = shutdown.send(());
        }
        let _stopped = self.hard_stop.send(true);
    }
}

async fn bind() -> Result<(TcpListener, u16, String), ServeError> {
    let listener = TcpListener::bind((HARNESS_ENDPOINT_HOST, 0))
        .await
        .map_err(|source| ServeError::Bind { source })?;
    let port = listener
        .local_addr()
        .map_err(|source| ServeError::Port { source })?
        .port();
    let url = format!("http://{HARNESS_ENDPOINT_HOST}:{port}");
    Ok((listener, port, url))
}

fn serve_task(listener: TcpListener, app: Router, stopped: oneshot::Receiver<()>) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    let _task = tasks.spawn(async move {
        let shutdown = async move {
            let _received = stopped.await;
        };
        let _outcome = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await;
    });
    tasks
}

fn gateway_sender(
    endpoint: &ModelEndpoint,
    injected: Option<Arc<dyn GatewaySend>>,
) -> Result<Option<Arc<dyn GatewaySend>>, ServeError> {
    if endpoint.gateway.is_none() {
        return Ok(None);
    }
    if let Some(sender) = injected {
        return Ok(Some(sender));
    }
    let policy = ProxyPolicy {
        no_proxy: String::new(),
        primary: BTreeMap::new(),
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    };
    let client = ProxiedClient::outbound(&Arc::new(policy))
        .map_err(|source| ServeError::Client { source })?;
    let sender: Arc<dyn GatewaySend> = Arc::new(ProxiedGateway { client });
    Ok(Some(sender))
}
