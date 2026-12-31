use async_trait::async_trait;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult as Answer, MessagesExecuteStream,
};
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
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::value::RawValue;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::{SdkHooks, entry, messages, routed};
use crate::app::inference::google_sdk_call::{converted, executors::SourceStream};
use crate::app::inference::router_routing::failure::{
    class_failure, generic_failure, stream_failure,
};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

pub(crate) type DirectResult = Result<MessagesOutcome, MessagesCallError>;
type LoopResult = Result<Option<Answer>, GenericError>;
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
    if let Some(answer) = entry::prepare(hooks, state, &mut request.args).await? {
        return Ok(routed_answer(answer));
    }
    let input = with_args(&request, request.args.clone());
    let sent = executor.call(input).await?;
    let GenericOutcome::Json(body) = &sent else {
        return Ok(sent);
    };
    let port = Follow::Routed(state, executor, &request);
    let answer = Loop { port, hooks }.run(&request.args, body).await?;
    Ok(answer.map_or(sent, routed_answer))
}
fn with_args(source: &GenericRequest, args: RequestMap) -> GenericRequest {
    GenericRequest {
        args,
        call_type: source.call_type.clone(),
        logging: source.logging.clone(),
        caller: source.caller.clone(),
    }
}
fn routed_answer(answer: Answer) -> GenericOutcome {
    match answer {
        Answer::Response(value) => GenericOutcome::Json(value),
        Answer::None => GenericOutcome::Json(Json::Null),
        Answer::Stream(stream) => GenericOutcome::Stream(Box::new(SourceStream {
            items: frames(stream),
            hidden: HiddenParams::new(),
        })),
    }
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
            Some(AgenticResult::Response(raw)) => Some(Answer::Response(converted(raw)?)),
            Some(AgenticResult::Stream(events)) => Some(Answer::Stream(Box::new(events))),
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
// Only the inner native dispatcher consumes this flag. Advisor subcalls run their own hooks.
struct Prepared(AtomicBool);

pub(super) fn prepared() -> bool {
    Context::current()
        .get::<Prepared>()
        .is_some_and(|flag| flag.0.swap(false, Ordering::Relaxed))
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
        if let Some(answer) = entry::prepare(hooks, self.state, &mut args)
            .await
            .map_err(generic_failure)?
        {
            return returned(answer, Object::new());
        }
        let data = converted(&args).map_err(|class| class_failure(&class))?;
        let call = self.dispatch.dispatch(data, self.logging.clone());
        let context = Context::current_with_value(Prepared(AtomicBool::new(true)));
        let sent = call.with_context(context).await?;
        let MessagesOutcome::Message { body, hidden } = sent else {
            return Ok(sent);
        };
        let response = converted(&body).map_err(|class| class_failure(&class))?;
        let port = Follow::Direct(self);
        let answer = Loop { port, hooks }
            .run(&args, &response)
            .await
            .map_err(generic_failure)?;
        match answer {
            Some(value) => returned(value, hidden),
            None => Ok(MessagesOutcome::Message { body, hidden }),
        }
    }
}
pub(crate) fn returned(answer: Answer, hidden: Object) -> DirectResult {
    match answer {
        Answer::Response(value) => Ok(MessagesOutcome::Message {
            body: converted(value).map_err(|class| class_failure(&class))?,
            hidden,
        }),
        Answer::None => Err(class_failure(&plain_error("empty Messages result"))),
        Answer::Stream(events) => Ok(MessagesOutcome::Stream {
            source: SharedSource {
                items: frames(events),
                snapshot: None,
                buffered: None,
            },
            hidden,
        }),
    }
}
fn frames(events: Box<dyn MessagesExecuteStream>) -> ItemStream {
    stream::try_unfold(events, |mut reader| async move {
        let frame = reader
            .next_chunk()
            .await
            .map_err(|error| stream_failure(error.to_string()))?;
        Ok(frame.map(|bytes| (StreamItem::Bytes(Bytes::from(bytes)), reader)))
    })
    .boxed()
}
