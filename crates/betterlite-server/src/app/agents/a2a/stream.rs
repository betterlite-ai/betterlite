use std::sync::Arc;

use async_stream::stream;
use betterlite_a2a::client::retry::SendError;
use betterlite_a2a::errors::A2AError;
use betterlite_a2a::errors::retries::RetryCounts;
use betterlite_a2a::send::asend_message_streaming;
use betterlite_a2a::send::call::StreamCall;
use betterlite_a2a::send::deps::StreamingDeps;
use betterlite_a2a::send::error::{SendCallError, SendEntryError};
use betterlite_a2a::streaming_iterator::DEFAULT_MAX_RETAINED_BYTES;
use betterlite_logging::logging_state::correlation::{CorrelationContext, CorrelationSettings};
use betterlite_proxy::agent_endpoints::a2a_stream::error::StreamError;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    JsonStream, StreamOpen, UpstreamAgentStream,
};
use futures_util::StreamExt as _;

use super::runtime::A2aRuntime;
use super::send::{EntryError, WireRequest};

// B4814's asend_message_streaming over the runtime built at mount; the stream owns its deps, so it connects when first polled
pub struct A2aUpstream {
    pub runtime: Arc<A2aRuntime>,
}

impl UpstreamAgentStream for A2aUpstream {
    fn stream(&self, open: StreamOpen) -> JsonStream {
        let runtime = Arc::clone(&self.runtime);
        stream! {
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
                        yield event.map_err(raised);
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

// The generator frames a raised error once and runs the failure hook; only SDK call errors fit StreamError, so a bridge failure keeps its text
pub(super) fn raised(error: EntryError) -> StreamError {
    match error {
        SendEntryError::Call(call) => StreamError::Agent(Box::new(call)),
        SendEntryError::Bridge(bridge) => {
            tracing::error!(error = ?bridge, "the A2A completion bridge stream failed");
            let failed = A2AError::Base {
                message: bridge.to_string(),
                model: None,
                debug_info: None,
                retries: RetryCounts::default(),
            };
            let send = SendError::A2A(Box::new(failed));
            StreamError::Agent(Box::new(SendCallError::Send(send)))
        }
    }
}
