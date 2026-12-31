use std::sync::Arc;
use std::time::Instant;

use async_stream::stream;
use async_trait::async_trait;
use betterlite_a2a::completion_bridge::SystemSource;
use betterlite_a2a::errors::A2AError;
use betterlite_a2a::errors::retries::RetryCounts;
use betterlite_a2a::send::asend_message_streaming;
use betterlite_a2a::send::call::StreamCall;
use betterlite_a2a::send::deps::{BridgeDeps, NativeDeps, StreamingDeps};
use betterlite_a2a::send::error::{SendCallError, SendEntryError};
use betterlite_a2a::streaming_iterator::{
    DEFAULT_MAX_RETAINED_BYTES, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{CorrelationContext, CorrelationSettings};
use betterlite_proxy::agent_endpoints::a2a_stream::error::StreamError;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    JsonStream, StreamOpen, UpstreamAgentStream,
};
use chrono::Utc;
use futures_util::StreamExt as _;
use uuid::Uuid;

use super::runtime::A2aRuntime;
use super::send::{EntryError, WireRequest};

// the server has no success handler for the SDK's A2A accounting iterator, so its end-of-stream log goes nowhere
pub struct UnloggedStream;

#[async_trait]
impl StreamSuccessDispatch for UnloggedStream {
    async fn dispatch(&mut self, _logging: &mut LoggingState, _call: StreamSuccessCall) {}
}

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
            let started = Instant::now();
            let mut monotonic = move || started.elapsed();
            let mut correlation = CorrelationContext::default();
            let mut source = SystemSource;
            let deps = StreamingDeps {
                native: NativeDeps {
                    http: &runtime.http,
                    environment: &runtime.environment,
                    tls: &runtime.tls,
                    counter: &runtime.counter,
                    trace_ids: &|| Uuid::new_v4().to_string(),
                },
                clock: || Utc::now().fixed_offset(),
                monotonic: &mut monotonic,
                correlation: &mut correlation,
                correlation_settings: CorrelationSettings::default(),
                redactor: &runtime.redactor,
                dispatch: UnloggedStream,
                max_retained_bytes: DEFAULT_MAX_RETAINED_BYTES,
            };
            let mut bridge = BridgeDeps {
                completion: runtime.providers.completion.as_ref(),
                providers: &runtime.providers,
                source: &mut source,
            };
            match asend_message_streaming(call, None, deps, &mut bridge).await {
                Ok(mut events) => {
                    while let Some(event) = events.next().await {
                        yield event.map_err(stream_error);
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

// StreamError carries only the call's own errors, so a completion bridge failure travels as an A2AError with its text
pub(super) fn stream_error(error: EntryError) -> StreamError {
    let failed = match error {
        SendEntryError::Call(call) => call,
        SendEntryError::Bridge(bridge) => SendCallError::Client(A2AError::Base {
            message: bridge.to_string(),
            model: None,
            debug_info: None,
            retries: RetryCounts::default(),
        }),
    };
    StreamError::Agent(Box::new(failed))
}
