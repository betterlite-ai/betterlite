use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::response_id_traversal::response_id::{
    rewrite_typed_response, rewrite_value,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer,
};
use betterlite_core::api::responses_stream_driver::fallback::context;
use betterlite_core::api::responses_stream_driver::source::PayloadSource;
use betterlite_core::api::responses_stream_events::{
    BaseStreamStateInput, LoggingSnapshot, ResponsesStreamBaseState, StreamTimes, affinity,
    base_stream_state, identity,
    record::{ResponseTarget, response_target},
    terminal::Terminal,
};
use betterlite_core::api::responses_stream_hooks::{
    ResponsesStreamHooks, failed::maybe_raise_for_error_event,
};
use betterlite_core::api::responses_stream_primitives::state::ResponsesApiBase;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::api_base_lookup::{ApiBaseError, ApiBaseParams};
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as Event;
use betterlite_sdk::call_wrapper::error::plain_error;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use num_traits::ToPrimitive as _;

use crate::api::responses_routes::provider::bridge::{Bridged, BridgedError, run};
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const DONE: &[u8] = b"[DONE]";

pub(crate) struct ResponsesBridge {
    pub(super) state: Arc<ServerState>,
    pub(super) rows: Arc<RowInputs>,
    pub(super) caller: Option<Arc<UserAPIKeyAuth>>,
    pub(super) clock: Arc<dyn SuccessClock>,
}

struct NoApiBase;

impl ResponsesApiBase for NoApiBase {
    fn resolve(
        &self,
        _model: &str,
        _params: &ApiBaseParams,
    ) -> Result<Option<String>, ApiBaseError> {
        Ok(None)
    }
}

struct LiveEvents {
    source: Box<dyn PayloadSource>,
    state: Arc<ServerState>,
    stream: ResponsesStreamBaseState,
    clock: Arc<dyn SuccessClock>,
}

impl LiveEvents {
    fn new(live: CreateLive, state: Arc<ServerState>, clock: Arc<dyn SuccessClock>) -> Self {
        let CreateLive { setup, source } = live;
        Self {
            source,
            state,
            stream: stream_state(&setup, clock.now()),
            clock,
        }
    }

    fn event(&mut self, bytes: &[u8]) -> Result<Event, BridgedError> {
        let mut event: Event = serde_json::from_slice(bytes).map_err(BridgedError::Decode)?;
        let hooks = ResponsesStreamHooks {
            cache: None,
            cache_handler: None,
            success: None,
            failure: None,
            metadata: None,
            success_hook: None,
            chunk_hooks: Vec::new(),
            clock: Arc::clone(&self.clock),
            redactor: &self.state.executor.redactor,
        };
        maybe_raise_for_error_event(&hooks, &self.stream, &event)
            .map_err(|failure| BridgedError::Event(failure.exception))?;
        let provider = self.stream.custom_llm_provider.as_deref();
        let metadata = affinity::request_metadata(&self.stream);
        let rewritten = match response_target(&mut event) {
            Some(ResponseTarget::Typed(response)) => {
                rewrite_typed_response(response, provider, &metadata)
            }
            Some(ResponseTarget::Value(value)) => rewrite_value(value, provider, &metadata),
            None => Ok(()),
        };
        rewritten.map_err(BridgedError::Rewrite)?;
        let model_id = self.stream.hidden_params.model_id.as_deref();
        identity::encode(&mut event, provider, model_id).map_err(BridgedError::Rewrite)?;
        if Terminal::of(&event).is_some() {
            self.stream.completed_response = Some(event.clone());
        }
        Ok(event)
    }

    fn ended(&self) -> Option<Result<Event, BridgedError>> {
        if self.stream.completed_response.is_some() {
            return None;
        }
        let provider = self
            .stream
            .custom_llm_provider
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("provider");
        let message = format!(
            "litellm.APIConnectionError: {provider} closed the responses stream before any terminal event (response.completed, response.incomplete or response.failed)"
        );
        let class = ErrorClass::ApiConnection(Box::new(context(message, &self.stream)));
        Some(Err(BridgedError::Event(class)))
    }
}

fn stream_state(setup: &StreamSetup, now: DateTime<FixedOffset>) -> ResponsesStreamBaseState {
    base_stream_state(&BaseStreamStateInput {
        model: &setup.model,
        custom_llm_provider: Some(setup.custom_llm_provider.as_str()),
        litellm_metadata: setup.litellm_metadata.as_ref(),
        request_data: setup.request_data.as_ref(),
        call_type: setup.call_type.as_deref(),
        logging: LoggingSnapshot {
            start_time: None,
            litellm_params: IndexMap::new(),
        },
        headers: &IndexMap::new(),
        api_base: &NoApiBase,
        times: StreamTimes {
            now,
            created_timestamp: now.timestamp().to_f64().unwrap_or_default(),
        },
        max_streaming_duration_seconds: None,
    })
}

#[async_trait]
impl AsyncResponsesEventStream for LiveEvents {
    type Error = BridgedError;

    async fn next_event(&mut self) -> Option<Result<Event, BridgedError>> {
        loop {
            let bytes = match self.source.next_payload().await {
                Some(Ok(bytes)) => bytes,
                Some(Err(error)) => return Some(Err(BridgedError::from(error))),
                None => return self.ended(),
            };
            if bytes.as_slice() == DONE {
                return self.ended();
            }
            match self.event(&bytes) {
                Err(BridgedError::Decode(_)) => {}
                decoded => return Some(decoded),
            }
        }
    }
}

#[async_trait]
impl AsyncResponsesOperation for ResponsesBridge {
    type Context = ();
    type Error = BridgedError;

    async fn aresponses(
        &self,
        request: &ResponsesRequest,
        (): (),
    ) -> Result<AsyncResponsesAnswer<BridgedError>, BridgedError> {
        match run(&self.state, &self.rows, self.caller.as_deref(), request).await? {
            Bridged::Response(response) => Ok(ResponsesAnswer::Complete(response)),
            Bridged::Live(live) => {
                let events: Box<dyn AsyncResponsesEventStream<Error = BridgedError>> = Box::new(
                    LiveEvents::new(*live, Arc::clone(&self.state), Arc::clone(&self.clock)),
                );
                Ok(ResponsesAnswer::Stream(events))
            }
        }
    }
}

impl OperationFailure for BridgedError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let status = match self {
            Self::Create(error) => return error.operation_class(scope),
            Self::Generic(error) => return error.class(),
            Self::Event(class) => return class.clone(),
            Self::Resolution(_) => 400,
            Self::Logging(_)
            | Self::Answer(_)
            | Self::Synthetic(_)
            | Self::Transport(_)
            | Self::SourceDecode(_)
            | Self::Decode(_)
            | Self::Rewrite(_)
            | Self::Chat => 500,
        };
        let text = scope.redactor.redact_string(&self.to_string());
        status_class(status, &text).unwrap_or_else(|| plain_error(&text))
    }
}
