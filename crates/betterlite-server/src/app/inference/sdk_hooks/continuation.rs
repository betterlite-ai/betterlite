use super::entry::EntryResult;
use async_trait::async_trait;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_core::api::messages_fake_stream::MessagesFakeStream;
use betterlite_core::api::messages_options::requested_optional_params;
use betterlite_core::api::responses_agentic_execution::{
    AgenticResult, LoggingView,
    dispatch::call_agentic_completion_hooks,
    executor::{
        AnthropicContinuation, CompletionCall, ContinuationExecutor, ResponsesContinuation,
    },
};
use betterlite_core::api::responses_hook_policy::safety::ApiSurface;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as Executor, GenericOutcome, GenericRequest,
};
use bytes::Bytes;
use futures_util::stream::{self, StreamExt as _};
use serde_json::value::RawValue;
use std::sync::{Arc, Mutex, PoisonError};

use super::{SdkHooks, entry, messages, routed};
use crate::app::inference::google_sdk_call::{converted, executors::SourceStream};
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::shared_stream::call::SharedSource;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

pub(crate) type DirectResult = Result<MessagesOutcome, MessagesCallError>;
type LoopResult = Result<Option<MessagesOutcome>, GenericError>;
enum Follow<'a> {
    Routed(&'a ServerState, &'a dyn Executor, &'a GenericRequest),
    Direct(&'a Direct<'a>),
}
struct Loop<'a> {
    port: Follow<'a>,
    hooks: &'a SdkHooks,
}
pub(super) async fn invoke(
    state: &ServerState,
    hooks: &SdkHooks,
    executor: &dyn Executor,
    mut request: GenericRequest,
) -> Result<GenericOutcome, GenericError> {
    if !(hooks.pre_request.is_empty() && hooks.search.is_empty())
        && let EntryResult::Returned(answer) = entry::run(hooks, state, &mut request.args, None)
            .await
            .map_err(|error| {
                let message = error.to_string();
                messages::status_class(error.status(), &message)
                    .unwrap_or_else(|| plain_error(&message))
            })?
    {
        return routed_answer(answer);
    }
    let input = with_args(&request, request.args.clone());
    let sent = executor.call(input).await?;
    let GenericOutcome::Json(body) = &sent else {
        return Ok(sent);
    };
    let port = Follow::Routed(state, executor, &request);
    let answer = Loop { port, hooks }.run(&request.args, body).await?;
    answer.map_or(Ok(sent), routed_answer)
}
fn with_args(source: &GenericRequest, args: RequestMap) -> GenericRequest {
    GenericRequest {
        args,
        call_type: source.call_type.clone(),
        logging: source.logging.clone(),
        caller: source.caller.clone(),
    }
}
fn routed_answer(answer: MessagesOutcome) -> Result<GenericOutcome, GenericError> {
    Ok(match answer {
        MessagesOutcome::Message { body, .. } => GenericOutcome::Json(converted(body)?),
        MessagesOutcome::Stream { source, .. } => GenericOutcome::Stream(Box::new(SourceStream {
            items: source.items,
            hidden: HiddenParams::new(),
        })),
    })
}
impl Loop<'_> {
    async fn run(&self, args: &RequestMap, body: &Json) -> LoopResult {
        let marker = args.get("_websearch_interception_converted_stream");
        let log = LoggingView {
            call_id: text(args, "litellm_call_id"),
            agentic_loop_params: None,
            websearch_converted_stream: matches!(marker, Some(Json::Bool(true))),
        };
        if self.hooks.agentic.is_empty() && !log.websearch_converted_stream {
            return Ok(None);
        }
        let model = text(args, "model").unwrap_or_default();
        let provider = text(args, "custom_llm_provider")
            .or_else(|| model.split_once('/').map(|pair| pair.0))
            .unwrap_or("anthropic");
        let response: Box<RawValue> = converted(body)?;
        let messages: Vec<FollowupMessage> = converted(args.get("messages"))?;
        let mut kwargs = args.clone();
        let named = ["model", "messages", "stream", "max_tokens"];
        kwargs.retain(|key, _| !named.contains(&key.as_str()));
        let options = requested_optional_params(args, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let call = CompletionCall {
            response: &response,
            model,
            messages: &messages,
            optional_params: &converted(options)?,
            logging: Some(log),
            stream: matches!(args.get("stream"), Some(Json::Bool(true))),
            custom_llm_provider: provider,
            kwargs: &kwargs,
            api_surface: ApiSurface::AnthropicMessages,
        };
        self.finish(&call).await
    }
    async fn finish(&self, call: &CompletionCall<'_>) -> LoopResult {
        let result = call_agentic_completion_hooks(call, &self.hooks.agentic, self)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        Ok(match result {
            Some(AgenticResult::Response(raw)) => Some(MessagesOutcome::Message {
                body: converted(raw)?,
                hidden: Object::new(),
            }),
            Some(AgenticResult::Stream(events)) => Some(streamed(events)),
            None => None,
        })
    }
}
#[async_trait]
impl ContinuationExecutor for Loop<'_> {
    type Error = GenericError;
    async fn responses(
        &self,
        _call: &ResponsesContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        Err(GenericError::from(plain_error(
            "expected anthropic_messages",
        )))
    }
    async fn anthropic_messages(
        &self,
        call: &AnthropicContinuation,
    ) -> Result<Box<RawValue>, GenericError> {
        let mut args = call.params.clone();
        args.insert("messages".to_owned(), converted(&call.messages)?);
        args.insert("model".to_owned(), Json::Text(call.model.clone()));
        args.insert("max_tokens".to_owned(), converted(call.max_tokens)?);
        args.insert("stream".to_owned(), Json::Bool(call.stream));
        match &self.port {
            Follow::Direct(port) => {
                let sent = port
                    .attempt(self.hooks, converted(args)?)
                    .await
                    .map_err(|error| plain_error(&error.to_string()))?;
                if let MessagesOutcome::Message { body, .. } = sent {
                    return Ok(converted(body)?);
                }
            }
            Follow::Routed(state, executor, source) => {
                let request = with_args(source, args);
                let next = routed::pre_called(self.hooks, request).await?;
                let sent = routed::settled(state, self.hooks, *executor, next).await?;
                if let GenericOutcome::Json(body) = sent {
                    return Ok(converted(body)?);
                }
            }
        }
        Err(GenericError::from(plain_error("expected a Messages reply")))
    }
}
pub(crate) struct Direct<'a> {
    pub(crate) state: &'a ServerState,
    pub(crate) dispatch: &'a dyn MessagesDispatch,
    pub(crate) logging: Option<Arc<Mutex<LoggingState>>>,
}
impl Direct<'_> {
    pub(crate) async fn call(&self, data: Object) -> DirectResult {
        let hooks = SdkHooks::snapshot(&self.state.sdk_callbacks, &self.state.shared.proxy_logging)
            .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
        self.attempt(&hooks, data).await
    }
    async fn attempt(&self, hooks: &SdkHooks, data: Object) -> DirectResult {
        let request = messages::pre_call(hooks, data).await?;
        if let (Some(log), Some(Json::Bool(stream))) = (&self.logging, request.get("stream")) {
            log.lock().unwrap_or_else(PoisonError::into_inner).stream = Some(*stream);
        }
        let sent = self.invoke(hooks, request.clone()).await;
        messages::settle(hooks, &request, sent).await
    }
    async fn invoke(&self, hooks: &SdkHooks, mut args: RequestMap) -> DirectResult {
        let agent = text(&args, "model").is_some_and(|model| model.starts_with("a2a/"));
        let sent = match entry::run(hooks, self.state, &mut args, (!agent).then_some(self)).await? {
            EntryResult::Returned(outcome) => return Ok(outcome),
            EntryResult::Native(outcome) => outcome,
            EntryResult::Prepared => {
                let data = converted(&args).map_err(|class| class_failure(&class))?;
                self.dispatch.dispatch(data, self.logging.clone()).await?
            }
        };
        let MessagesOutcome::Message { body, hidden } = sent else {
            return Ok(sent);
        };
        let response = converted(&body).map_err(|class| class_failure(&class))?;
        let port = Follow::Direct(self);
        let answer = Loop { port, hooks }
            .run(&args, &response)
            .await
            .map_err(generic_failure)?;
        let Some(mut reply) = answer else {
            return Ok(MessagesOutcome::Message { body, hidden });
        };
        *reply.hidden_mut() = hidden;
        Ok(reply)
    }
}
pub(crate) fn streamed(events: MessagesFakeStream) -> MessagesOutcome {
    let items = stream::iter(events)
        .map(|frame| Ok(StreamItem::Bytes(Bytes::from(frame))))
        .boxed();
    let source = SharedSource {
        items,
        snapshot: None,
        buffered: None,
    };
    MessagesOutcome::Stream {
        source,
        hidden: Object::new(),
    }
}
