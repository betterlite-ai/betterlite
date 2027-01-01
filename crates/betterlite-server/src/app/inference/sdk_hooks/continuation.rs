use super::entry::{Entry, EntryResult, dispatcher};
use super::{Json, RequestMap as Args, SdkHooks, converted, messages, routed};
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, agents::AgentBridge};
use crate::shared_stream::call::SharedSource;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use async_trait::async_trait;
use betterlite_core::api::messages_fake_stream::MessagesFakeStream;
use betterlite_core::api::messages_options::requested_optional_params;
use betterlite_core::api::responses_agentic_execution::dispatch::call_agentic_completion_hooks;
use betterlite_core::api::responses_agentic_execution::executor::{
    AnthropicContinuation, CompletionCall, ContinuationExecutor, ResponsesContinuation,
};
use betterlite_core::api::responses_agentic_execution::{AgenticResult, LoggingView};
use betterlite_core::api::responses_hook_policy::safety::ApiSurface;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as Executor, GenericOutcome, GenericRequest, error::GenericError,
};
use bytes::Bytes;
use futures_util::stream::{self, StreamExt as _};
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::value::RawValue;
use std::sync::{Arc, Mutex, PoisonError};

pub(crate) type DirectResult = Result<MessagesOutcome, MessagesCallError>;
type State = Arc<ServerState>;
type Reply = Result<Box<RawValue>, GenericError>;
type LoopResult = Result<Option<MessagesOutcome>, GenericError>;
enum Follow<'call> {
    Routed(&'call State, &'call dyn Executor, &'call GenericRequest),
    Direct(&'call State, &'call Direct<'call>),
}
struct Loop<'call> {
    port: Follow<'call>,
    hooks: &'call SdkHooks,
}
pub(super) async fn invoke(
    state: &State,
    hooks: &SdkHooks,
    executor: &dyn Executor,
    mut request: GenericRequest,
) -> Result<GenericOutcome, GenericError> {
    if !hooks.pre_request.is_empty() || !hooks.search.is_empty() || !hooks.agentic.is_empty() {
        let entry = Entry::new(&request.args, None);
        let result = entry.run(hooks, state, &mut request.args).await;
        if let EntryResult::Returned(answer) = result.map_err(|error| entry.failure(&error))? {
            return routed_answer(answer);
        }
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
fn with_args(source: &GenericRequest, args: Args) -> GenericRequest {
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
    async fn run(&self, args: &Args, body: &Json) -> LoopResult {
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
        let fallback = model.split_once('/').map_or("anthropic", |pair| pair.0);
        let mut kwargs = args.clone();
        let named = ["model", "messages", "stream", "max_tokens"];
        kwargs.retain(|key, _| !named.contains(&key.as_str()));
        let options = requested_optional_params(args, None)
            .map_err(|error| plain_error(&error.to_string()))?;
        let raw: Box<RawValue> = converted(body)?;
        let messages: Vec<_> = converted(args.get("messages"))?;
        let call = CompletionCall {
            response: &raw,
            model,
            messages: &messages,
            optional_params: &converted(options)?,
            logging: Some(log),
            stream: matches!(args.get("stream"), Some(Json::Bool(true))),
            custom_llm_provider: text(args, "custom_llm_provider").unwrap_or(fallback),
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
    async fn responses(&self, _call: &ResponsesContinuation) -> Reply {
        Err(GenericError::from(plain_error("expected a Messages call")))
    }
    async fn anthropic_messages(&self, call: &AnthropicContinuation) -> Reply {
        let mut args = call.params.clone();
        args.insert("messages".to_owned(), converted(&call.messages)?);
        args.insert("model".to_owned(), Json::Text(call.model.clone()));
        args.insert("max_tokens".to_owned(), converted(call.max_tokens)?);
        args.insert("stream".to_owned(), Json::Bool(call.stream));
        match &self.port {
            Follow::Direct(state, port) => {
                let next = port.attempt(state, self.hooks, converted(args)?);
                let sent = next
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
type Log = Arc<Mutex<LoggingState>>;
pub(crate) enum Direct<'call> {
    Native(&'call dyn MessagesDispatch, Option<&'call Log>),
    Agent(&'call AgentBridge<'call>),
}
impl Direct<'_> {
    pub(crate) async fn call(&self, state: &State, data: Object) -> DirectResult {
        let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging)
            .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
        self.attempt(state, &hooks, data).await
    }
    async fn attempt(&self, state: &State, hooks: &SdkHooks, data: Object) -> DirectResult {
        let request = messages::pre_call(hooks, data).await?;
        let stream_flag = request.get("stream");
        if let (Self::Native(_, Some(log)), Some(Json::Bool(stream))) = (self, stream_flag) {
            log.lock().unwrap_or_else(PoisonError::into_inner).stream = Some(*stream);
        }
        let sent = self.send(state, hooks, request.clone()).await;
        messages::settle(hooks, &request, sent).await
    }
    async fn send(&self, state: &State, hooks: &SdkHooks, mut args: Args) -> DirectResult {
        if let Self::Native(dispatch, log) = self
            && hooks.pre_request.is_empty()
            && hooks.search.is_empty()
            && hooks.agentic.is_empty()
            && !args.contains_key("_websearch_interception_converted_stream")
        {
            let data = converted(args).map_err(|class| class_failure(&class))?;
            let context = Context::current_with_value(Mutex::new(Some(SdkHooks::default())));
            return dispatch
                .dispatch(data, log.cloned())
                .with_context(context)
                .await;
        }
        let entry = Entry::new(&args, dispatcher(state, self)?);
        let sent = match entry.run(hooks, state, &mut args).await? {
            EntryResult::Returned(outcome) => return Ok(outcome),
            EntryResult::Sent(outcome) => match self {
                Self::Native(..) => outcome,
                Self::Agent(agent) => agent.send(&args).await?,
            },
        };
        let MessagesOutcome::Message { body, hidden } = sent else {
            return Ok(sent);
        };
        let response = converted(&body).map_err(|class| class_failure(&class))?;
        let port = Follow::Direct(state, self);
        let result = Loop { port, hooks }.run(&args, &response).await;
        if let Some(mut reply) = result.map_err(generic_failure)? {
            *reply.hidden_mut() = hidden;
            return Ok(reply);
        }
        Ok(MessagesOutcome::Message { body, hidden })
    }
}
pub(crate) fn streamed(events: MessagesFakeStream) -> MessagesOutcome {
    let frames = events.map(|frame| Ok(StreamItem::Bytes(Bytes::from(frame))));
    let items = stream::iter(frames).boxed();
    let source = SharedSource {
        items,
        snapshot: None,
        buffered: None,
    };
    let hidden = Object::new();
    MessagesOutcome::Stream { source, hidden }
}
