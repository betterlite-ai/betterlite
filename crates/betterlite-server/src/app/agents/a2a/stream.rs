use std::sync::Arc;

use async_stream::stream;
use betterlite_a2a::completion_bridge::dispatch::BridgeError;
use betterlite_a2a::send::asend_message_streaming;
use betterlite_a2a::send::call::StreamCall;
use betterlite_a2a::send::deps::StreamingDeps;
use betterlite_a2a::send::error::{SendCallError, SendEntryError};
use betterlite_a2a::streaming_iterator::DEFAULT_MAX_RETAINED_BYTES;
use betterlite_core::agents::json::AgentJson;
use betterlite_logging::logging_state::correlation::{CorrelationContext, CorrelationSettings};
use betterlite_proxy::agent_endpoints::a2a_stream::error::StreamError;
use betterlite_proxy::agent_endpoints::a2a_stream::framing::{INTERNAL_ERROR, error_event};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    JsonStream, StreamOpen, UpstreamAgentStream,
};
use betterlite_redact::secret::Redactor;
use futures_util::StreamExt as _;
use thiserror::Error;

use super::runtime::A2aRuntime;
use super::send::{EntryError, WireRequest};
use crate::app::agents::a2a_ports::error::{A2aCompletionError, A2aProviderError};

// B4814's asend_message_streaming over the runtime built at mount; the stream owns its deps, so it connects when first polled
pub struct A2aUpstream {
    pub runtime: Arc<A2aRuntime>,
}

impl UpstreamAgentStream for A2aUpstream {
    fn stream(&self, open: StreamOpen) -> JsonStream {
        let runtime = Arc::clone(&self.runtime);
        stream! {
            let request_id = open.request_id.clone();
            let call = match stream_call(open) {
                Ok(call) => call,
                Err(error) => {
                    yield Err(StreamError::Agent(Box::new(error)));
                    return;
                }
            };
            let started = (runtime.source.monotonic)();
            let mut monotonic = || (runtime.source.monotonic)().duration_since(started);
            let mut correlation = CorrelationContext::default();
            let mut source = runtime.source;
            let trace = || (runtime.source.uuid)().to_string();
            let (native, mut bridge) = runtime.send_ports(&mut source, &trace);
            let deps = StreamingDeps {
                native,
                clock: || (runtime.source.wall)().fixed_offset(),
                monotonic: &mut monotonic,
                correlation: &mut correlation,
                correlation_settings: CorrelationSettings::default(),
                redactor: &runtime.redactor,
                dispatch: runtime.as_ref(),
                max_retained_bytes: DEFAULT_MAX_RETAINED_BYTES,
            };
            match Box::pin(asend_message_streaming(call, None, deps, &mut bridge)).await {
                Ok(mut events) => {
                    while let Some(event) = events.next().await {
                        yield event.or_else(|error| {
                            StreamIssue::from(error).wire(&request_id, &runtime.redactor)
                        });
                    }
                }
                Err(error) => yield Err(StreamError::Agent(Box::new(error))),
            }
        }
        .boxed()
    }
}

pub(super) fn stream_call(open: StreamOpen) -> Result<StreamCall, SendCallError> {
    let wire = WireRequest {
        id: &open.request_id,
        params: &open.params,
    };
    let request = serde_json::to_value(wire)
        .and_then(serde_json::from_value)
        .map_err(|source| SendCallError::Json {
            value: "stream request",
            source,
        })?;
    let metadata = open
        .metadata
        .map(serde_json::from_value)
        .transpose()
        .map_err(|source| SendCallError::Json {
            value: "stream metadata",
            source,
        })?;
    let proxy_server_request = open
        .proxy_server_request
        .map(serde_json::from_value)
        .transpose()
        .map_err(|source| SendCallError::Json {
            value: "proxy server request",
            source,
        })?;
    Ok(StreamCall {
        a2a_client: None,
        request,
        api_base: open.api_base,
        litellm_params: open.litellm_params.unwrap_or_default(),
        agent_id: open.agent_id,
        metadata,
        proxy_server_request,
        agent_extra_headers: open
            .agent_extra_headers
            .map(|pairs| pairs.into_iter().collect()),
    })
}

#[derive(Debug, Error)]
pub(super) enum StreamIssue {
    #[error(transparent)]
    Native(Box<SendCallError>),
    #[error("{0}")]
    Bridge(#[source] Box<BridgeError<A2aCompletionError, A2aProviderError>>),
}

impl From<EntryError> for StreamIssue {
    fn from(error: EntryError) -> Self {
        match error {
            SendEntryError::Call(call) => Self::Native(Box::new(call)),
            SendEntryError::Bridge(bridge) => Self::Bridge(Box::new(bridge)),
        }
    }
}

impl StreamIssue {
    // The relay's Agent error only carries native SDK failures. Bridge failures use its JSON-RPC error envelope.
    pub(super) fn wire(
        self,
        id: &AgentJson,
        redactor: &Redactor,
    ) -> Result<AgentJson, StreamError> {
        match self {
            Self::Native(error) => Err(StreamError::Agent(error)),
            Self::Bridge(error) => {
                let message = redactor.redact_internal_details(&error.to_string());
                Ok(error_event(id, INTERNAL_ERROR, &message))
            }
        }
    }
}
