use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_core::api::messages_native_execute::{
    entry::MessagesEntryResult, error::MessagesExecuteError, pipeline::MessagesEntryOutcome,
};
use betterlite_core::api::messages_options::requested_optional_params;
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_agentic_execution::{
    AgenticResult, LoggingView,
    dispatch::call_agentic_completion_hooks,
    executor::{
        AnthropicContinuation, CompletionCall, ContinuationExecutor, ResponsesContinuation,
    },
};
use betterlite_core::api::responses_hook_policy::safety::ApiSurface;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use serde_json::Number;
use serde_json::value::{RawValue, to_raw_value};

use super::{SdkHooks, direct::Direct, entry, messages::status_class, routed};
use crate::messages_call::cached::routed::ReplayStream;
use crate::state::ServerState;

pub(super) enum Follow<'a> {
    Routed(
        &'a ServerState,
        &'a dyn GenericCallExecutor,
        &'a GenericRequest,
    ),
    Direct(&'a Direct),
}

struct Loop<'a> {
    port: &'a Follow<'a>,
    hooks: &'a SdkHooks,
}

pub(super) fn entry_error(error: MessagesExecuteError) -> GenericError {
    let class = if let MessagesExecuteError::Raised(value) = &error {
        value
            .status
            .and_then(|status| status_class(status, &value.message))
            .unwrap_or_else(|| plain_error(&value.message))
    } else if let MessagesExecuteError::Classified(value) = &error {
        value.as_ref().clone()
    } else {
        plain_error(&error.to_string())
    };
    GenericError::from(FailureCause::Messages {
        class,
        error: Arc::new(error),
    })
}

pub(super) async fn invoke(
    state: &ServerState,
    hooks: &SdkHooks,
    executor: &dyn GenericCallExecutor,
    mut request: GenericRequest,
) -> Result<GenericOutcome, GenericError> {
    if !hooks.pre_request.is_empty() || !hooks.search.is_empty() {
        let prepared = entry::prepare(hooks, state, request.args.clone()).await?;
        match prepared {
            MessagesEntryOutcome::Dispatch(next) => {
                entry::project(&mut request.args, next.dispatch)
            }
            MessagesEntryOutcome::Returned(answer) => return returned(answer).await,
        }
    }
    if hooks.agentic.is_empty() && !logging(&request.args).websearch_converted_stream {
        return executor.call(request).await;
    }
    let source = GenericRequest {
        args: request.args.clone(),
        call_type: request.call_type.clone(),
        caller: request.caller.clone(),
        logging: request.logging.clone(),
    };
    let sent = executor.call(request).await?;
    let GenericOutcome::Json(body) = &sent else {
        return Ok(sent);
    };
    let port = Follow::Routed(state, executor, &source);
    match port.run(hooks, &source.args, body).await? {
        None => Ok(sent),
        Some(AgenticResult::Stream(stream)) => Ok(events(stream.collect())),
        Some(AgenticResult::Response(raw)) => {
            let value =
                serde_json::from_str(raw.get()).map_err(|error| plain_error(&error.to_string()))?;
            Ok(GenericOutcome::Json(value))
        }
    }
}

async fn returned(answer: MessagesEntryResult) -> Result<GenericOutcome, GenericError> {
    match answer {
        MessagesEntryResult::Response(value) => Ok(GenericOutcome::Json(value)),
        MessagesEntryResult::None => Ok(GenericOutcome::Json(Json::Null)),
        MessagesEntryResult::Stream(mut stream) => {
            let mut chunks = VecDeque::new();
            while let Some(frame) = stream.next_chunk().await.map_err(entry_error)? {
                chunks.push_back(frame);
            }
            Ok(events(chunks))
        }
    }
}

impl Follow<'_> {
    async fn send(&self, hooks: &SdkHooks, args: RequestMap) -> Result<Json, GenericError> {
        let (state, executor, source) = match self {
            Self::Direct(port) => return port.send(hooks, args).await,
            Self::Routed(state, executor, source) => (state, executor, source),
        };
        let request = GenericRequest {
            args,
            call_type: source.call_type.clone(),
            logging: source.logging.clone(),
            caller: source.caller.clone(),
        };
        let next = routed::pre_called(hooks, request).await?;
        let GenericOutcome::Json(body) = routed::settled(state, hooks, *executor, next).await?
        else {
            return Err(GenericError::from(plain_error(
                "a Messages continuation expected JSON",
            )));
        };
        Ok(body)
    }

    pub(super) async fn run(
        &self,
        hooks: &SdkHooks,
        args: &RequestMap,
        body: &Json,
    ) -> Result<Option<AgenticResult>, GenericError> {
        let Some(Json::List(items)) = args.get("messages") else {
            return Ok(None);
        };
        let model = text(args, "model").unwrap_or_default();
        let provider = text(args, "custom_llm_provider")
            .or_else(|| model.split_once('/').map(|pair| pair.0))
            .unwrap_or("anthropic");
        let response = to_raw_value(body).map_err(|error| plain_error(&error.to_string()))?;
        let messages: Vec<FollowupMessage> =
            transcode(items).map_err(|error| plain_error(&error.to_string()))?;
        let mut kwargs = args.clone();
        for field in ["model", "messages", "stream", "max_tokens"] {
            kwargs.shift_remove(field);
        }
        let options = requested_optional_params(args, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let params = transcode(&options).map_err(|error| plain_error(&error.to_string()))?;
        let call = CompletionCall {
            response: &response,
            model,
            messages: &messages,
            optional_params: &params,
            logging: Some(logging(args)),
            stream: matches!(args.get("stream"), Some(Json::Bool(true))),
            custom_llm_provider: provider,
            kwargs: &kwargs,
            api_surface: ApiSurface::AnthropicMessages,
        };
        let handler = Loop { port: self, hooks };
        call_agentic_completion_hooks(&call, &hooks.agentic, &handler)
            .await
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))
    }
}

fn logging(args: &RequestMap) -> LoggingView<'_> {
    let converted = args.get("_websearch_interception_converted_stream");
    LoggingView {
        call_id: text(args, "litellm_call_id"),
        agentic_loop_params: None,
        websearch_converted_stream: matches!(converted, Some(Json::Bool(true))),
    }
}

fn events(stream: VecDeque<Vec<u8>>) -> GenericOutcome {
    GenericOutcome::Stream(Box::new(ReplayStream {
        replay: Events(stream),
        hidden: HiddenParams::new(),
    }))
}

#[async_trait]
impl ContinuationExecutor for Loop<'_> {
    type Error = GenericError;
    async fn responses(
        &self,
        _call: &ResponsesContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        Err(GenericError::from(plain_error(
            "a Messages continuation requires anthropic_messages",
        )))
    }
    async fn anthropic_messages(
        &self,
        call: &AnthropicContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        let mut args = call.params.clone();
        let messages =
            transcode(&call.messages).map_err(|error| plain_error(&error.to_string()))?;
        args.insert("messages".to_owned(), messages);
        args.insert("model".to_owned(), Json::Text(call.model.clone()));
        args.insert(
            "max_tokens".to_owned(),
            Json::Number(Number::from(call.max_tokens)),
        );
        args.insert("stream".to_owned(), Json::Bool(call.stream));
        let body = self.port.send(self.hooks, args).await?;
        Ok(to_raw_value(&body).map_err(|error| plain_error(&error.to_string()))?)
    }
}

struct Events(VecDeque<Vec<u8>>);

#[async_trait]
impl MessagesProviderStream for Events {
    type Error = Infallible;
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.0.pop_front())
    }
}
