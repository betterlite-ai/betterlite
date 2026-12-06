use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::collector::CollectorAddress;
use futures_util::future::{Either, select};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, split};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::bind::{AcceptedStream, Listener, bind};
use super::line::{CollectorFrame, MAX_EVENT_BYTES, decode_collector_line};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SpendEventError {
    #[error("{message}")]
    Failed { message: String },
}

#[async_trait]
pub trait SpendEventHandler: Send + Sync {
    async fn handle(&self, line: Vec<u8>) -> Result<(), SpendEventError>;
}

#[derive(Debug, Error)]
pub enum CollectorError {
    #[error("the collector socket directory {path} could not be created: {source}")]
    Directory {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("the stale collector socket {path} could not be removed: {source}")]
    StaleSocket {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("the collector address {address} could not be bound: {source}")]
    Bind {
        address: String,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectorReport {
    pub received: usize,
    pub handled: usize,
    pub failed: usize,
    pub cut: usize,
}

#[derive(Debug, Default)]
pub(super) struct Counters {
    pub(super) received: AtomicUsize,
    pub(super) handled: AtomicUsize,
    pub(super) failed: AtomicUsize,
}

pub(super) struct ConsumerCore {
    pub(super) handler: Arc<dyn SpendEventHandler>,
    pub(super) counters: Arc<Counters>,
    pub(super) limit: usize,
}

pub struct SpendEventConsumer {
    handler: Arc<dyn SpendEventHandler>,
    counters: Arc<Counters>,
    half_close: watch::Sender<bool>,
    open: watch::Sender<usize>,
}

impl SpendEventConsumer {
    #[must_use]
    pub fn new(handler: Arc<dyn SpendEventHandler>) -> Self {
        Self {
            handler,
            counters: Arc::new(Counters::default()),
            half_close: watch::channel(false).0,
            open: watch::channel(0_usize).0,
        }
    }

    // Binds the B1708 address, accepts until stop fires, then half-closes and drains like SpendEventConsumer.
    pub async fn run<Stop>(
        &self,
        address: &CollectorAddress,
        drain_timeout: Duration,
        stop: Stop,
    ) -> Result<CollectorReport, CollectorError>
    where
        Stop: Future<Output = ()>,
    {
        let mut connections = JoinSet::new();
        self.accept_until_stopped(bind(address).await?, stop, &mut connections)
            .await;
        let cut = self.drain(drain_timeout).await;
        let report = CollectorReport {
            received: self.counters.received.load(Ordering::Relaxed),
            handled: self.counters.handled.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            cut,
        };
        tracing::info!(
            received = report.received,
            handled = report.handled,
            failed = report.failed,
            connections_cut = report.cut,
            "collector: stopping"
        );
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        Ok(report)
    }

    async fn accept_until_stopped<Stop>(
        &self,
        listener: Listener,
        stop: Stop,
        connections: &mut JoinSet<()>,
    ) where
        Stop: Future<Output = ()>,
    {
        let mut shutdown = pin!(stop);
        loop {
            let outcome = select(pin!(listener.accept()), shutdown.as_mut()).await;
            let Either::Left((accepted, _shutdown)) = outcome else {
                break;
            };
            match accepted {
                Ok(connection) => self.spawn_accepted(connection, connections),
                Err(error) => tracing::warn!(%error, "collector: accepting a producer failed"),
            }
        }
    }

    fn spawn_accepted(&self, accepted: AcceptedStream, connections: &mut JoinSet<()>) {
        let core = ConsumerCore {
            handler: Arc::clone(&self.handler),
            counters: Arc::clone(&self.counters),
            limit: MAX_EVENT_BYTES,
        };
        let open = self.open.clone();
        let half_close = self.half_close.subscribe();
        match accepted {
            AcceptedStream::Unix(stream) => {
                connections.spawn(serve_connection(stream, core, open, half_close));
            }
            AcceptedStream::Tcp(stream) => {
                connections.spawn(serve_connection(stream, core, open, half_close));
            }
        }
    }

    async fn drain(&self, drain_timeout: Duration) -> usize {
        if self.half_close.send(true).is_err() {
            tracing::debug!("collector: no producer connection to half-close");
        }
        let mut open = self.open.subscribe();
        let wait = open.wait_for(|count| *count == 0);
        if timeout(drain_timeout, wait).await.is_err() {
            tracing::debug!("collector: the drain timeout ended with producers still connected");
        }
        *self.open.borrow()
    }
}

pub(super) async fn serve_connection<S>(
    stream: S,
    core: ConsumerCore,
    open: watch::Sender<usize>,
    mut half_close: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    open.send_modify(|count| *count = count.saturating_add(1));
    let (mut reader, mut writer) = split(stream);
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        let read = match select(
            pin!(half_close.changed()),
            pin!(reader.read_buf(&mut buffer)),
        )
        .await
        {
            Either::Left((_signal, _pending)) => {
                if writer.shutdown().await.is_err() {
                    tracing::debug!("collector: the producer was gone before the half-close");
                }
                continue;
            }
            Either::Right((outcome, _waiting)) => outcome,
        };
        if let Err(error) = &read {
            tracing::warn!(%error, "collector: producer connection ended abnormally");
            break;
        }
        let Ok(bytes) = read else { continue };
        if bytes == 0 {
            if !buffer.is_empty() {
                tracing::error!(len = buffer.len(), "collector: discarding truncated event");
            }
            break;
        }
        if !consume_lines(&mut buffer, &core).await {
            break;
        }
    }
    open.send_modify(|count| *count = count.saturating_sub(1));
}

// One line at a time, in order, until the buffer runs dry or the record crosses the limit.
async fn consume_lines(buffer: &mut Vec<u8>, core: &ConsumerCore) -> bool {
    loop {
        match decode_collector_line(buffer, core.limit) {
            CollectorFrame::Complete(line) => {
                let event = line.to_vec();
                buffer.drain(..=event.len());
                core.counters.received.fetch_add(1, Ordering::Relaxed);
                match core.handler.handle(event).await {
                    Ok(()) => {
                        core.counters.handled.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        core.counters.failed.fetch_add(1, Ordering::Relaxed);
                        tracing::error!(%error, "collector: spend event failed");
                    }
                }
            }
            CollectorFrame::Split => return true,
            CollectorFrame::OverLimit => {
                let limit = core.limit;
                tracing::warn!("collector: spend event exceeded the {limit}-byte line limit");
                return false;
            }
        }
    }
}
