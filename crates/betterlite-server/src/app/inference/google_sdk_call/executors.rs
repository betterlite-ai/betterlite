use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_vertex::genai::session::Entry;
use futures_util::StreamExt as _;
use futures_util::stream;
use indexmap::IndexMap;

use super::{GoogleSdkCall, converted};
use crate::messages_call::outcome::MessagesOutcome;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

const HIDDEN_PARAMS: &str = "_hidden_params";

// factory_function's agenerate_content and agenerate_content_stream, with litellm.agenerate_content as the callable
pub(super) struct GenaiExecutor {
    pub(super) call: Arc<GoogleSdkCall>,
    pub(super) entry: Entry,
    pub(super) runtime: Arc<SdkRuntime>,
}

#[must_use]
pub fn genai_executors(call: &Arc<GoogleSdkCall>) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let runtime = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    [Entry::Await, Entry::AwaitStream]
        .into_iter()
        .map(|entry| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(GenaiExecutor {
                call: Arc::clone(call),
                entry,
                runtime: Arc::clone(&runtime),
            });
            (entry.call_type().to_owned(), executor)
        })
        .collect()
}

#[async_trait]
impl GenericCallExecutor for GenaiExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let mut logging = self.logging(&request)?;
        let data: JsonMap = converted(request.args)?;
        let outcome = Box::pin(self.call.answer(data, &mut logging, self.entry)).await?;
        match outcome {
            MessagesOutcome::Message { mut body, hidden } => {
                body.insert(HIDDEN_PARAMS.to_owned(), JsonValue::Object(hidden));
                Ok(GenericOutcome::Json(converted(body)?))
            }
            MessagesOutcome::Stream { source, hidden } => {
                Ok(GenericOutcome::Stream(Box::new(SourceStream {
                    items: source.items,
                    hidden: converted(hidden)?,
                })))
            }
        }
    }
}

impl GenaiExecutor {
    // function_setup's logging object for a call whose kwargs carry none: the router's GenericRequest has no slot for the proxy's
    fn logging(&self, request: &GenericRequest) -> Result<LoggingState, ErrorClass> {
        let mut correlation = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            self.logging_init(request),
            setup,
            &self.call.session.redactor,
            || self.runtime.next_call_id(),
            || self.runtime.monotonic(),
        )
        .map_err(|error| plain_error(&error.to_string()))
    }

    // the call type from the request's name, the call id from litellm_call_id, the metadata from litellm_metadata
    pub(super) fn logging_init(&self, request: &GenericRequest) -> LoggingInit {
        let args = &request.args;
        let call_id = text(args, "litellm_call_id").unwrap_or_else(|| self.runtime.next_call_id());
        let mut litellm_params = IndexMap::new();
        if let Some(metadata) = args.get("litellm_metadata") {
            litellm_params.insert("metadata".to_owned(), metadata.clone());
        }
        LoggingInit {
            model: text(args, "model").unwrap_or_default(),
            call_type: request.call_type.clone(),
            start_time: self.runtime.now(),
            litellm_call_id: call_id,
            function_id: String::new(),
            messages: None,
            stream: Some(matches!(
                self.entry,
                Entry::BlockingStream | Entry::AwaitStream
            )),
            litellm_trace_id: text(args, "litellm_trace_id"),
            kwargs: args.clone(),
            litellm_params,
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        }
    }
}

fn text(args: &RequestMap, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// The generate content stream as the router's fallback wrapper reads it: raw frames and the hidden params, nothing buffered
pub(crate) struct SourceStream {
    pub(crate) items: ItemStream,
    pub(crate) hidden: HiddenParams,
}

#[async_trait]
impl GenericStream for SourceStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        match self.items.next().await {
            Some(Ok(StreamItem::Bytes(frame))) => Ok(Some(frame.to_vec())),
            Some(Ok(StreamItem::Text(frame))) => Ok(Some(frame.into_bytes())),
            Some(Ok(StreamItem::Chunk(_))) => Err(GenericError::from(plain_error(
                "the generate content stream answered a parsed chunk",
            ))),
            Some(Err(failure)) => Err(GenericError::from(plain_error(&failure.message))),
            None => Ok(None),
        }
    }

    async fn close(&mut self) {
        self.items = stream::empty().boxed();
    }

    fn hidden_params(&self) -> HiddenParams {
        self.hidden.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}
