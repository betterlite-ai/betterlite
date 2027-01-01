use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::registry::StreamRegistry;
use super::retention::RetentionBudget;
use super::{
    ClientRelay, MessagesChunkSource, RelayHandle, RelayLimits, StreamFailureLogging, relay_pump,
    spawn_relay,
};
use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_sse_events::stream::MessagesProviderStream;
use crate::api::messages_stream_logging::MessagesStreamLogging;
use crate::api::messages_stream_logging::seams::{ReportedFailure, StreamSeams};
use crate::api::messages_stream_logging::slots::StreamSlots;

#[async_trait]
impl<S, E> MessagesProviderStream for ClientRelay<S, E>
where
    S: StreamSeams,
    E: Clone + Send + Sync,
{
    type Error = E;

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        self.next_client_chunk().await.map_err(Arc::unwrap_or_clone)
    }
}

// HTTP reads can split an event anywhere. The gateway's generator owns framing and its own wire limits.
pub struct HttpRelay<S, F> {
    pub logging: MessagesStreamLogging<S>,
    pub failure_logging: Arc<F>,
    pub request_body: IndexMap<String, Json>,
    pub boundaries: ApiLimits,
    pub limits: RelayLimits,
    pub registry: Arc<StreamRegistry>,
    pub superseded: Arc<AtomicBool>,
    pub slots: Arc<StreamSlots>,
    pub tasks: TaskTracker,
}

impl<S: StreamSeams + 'static, F: StreamFailureLogging + 'static> HttpRelay<S, F> {
    #[must_use]
    pub fn start<P>(self, stream: P) -> RelayHandle<S, P::Error>
    where
        P: MessagesChunkSource + Send + 'static,
        P::Error: Clone + Send + Sync + 'static,
        ReportedFailure: From<P::Error>,
    {
        let mut pump = relay_pump(
            self.logging,
            self.failure_logging,
            self.request_body,
            self.boundaries,
            self.limits,
        );
        pump.http = Some(HttpMode {
            superseded: self.superseded,
            slots: self.slots,
            tasks: self.tasks,
            truncated: false,
        });
        spawn_relay(stream, pump, self.limits, self.registry, None)
    }
}

pub(super) struct HttpMode {
    pub(super) superseded: Arc<AtomicBool>,
    pub(super) slots: Arc<StreamSlots>,
    pub(super) tasks: TaskTracker,
    truncated: bool,
}

impl HttpMode {
    pub(super) fn retain(
        &mut self,
        budget: &mut RetentionBudget,
        chunks: &mut Vec<Vec<u8>>,
        bytes: &[u8],
    ) {
        if self.truncated {
            return;
        }
        if let Err(error) = budget.accept(bytes.len()) {
            tracing::warn!(%error, chunks = budget.chunks, bytes = budget.bytes, "only the retained prefix of the messages stream will be logged");
            self.truncated = true;
            return;
        }
        chunks.push(bytes.to_vec());
    }
}
