use super::{
    CallError, CallOutcome, ChatDeployment, ChatRequest, ChatTarget, Json, LoggingHandle, Provider,
    RequestMap, SdkHooks, converted,
};
use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::provider_chat_step::{
    ProviderFollowup,
    attempt::{ProviderAttempt, transport_only_base},
    run_provider_hooks,
};
use crate::app::inference::router_completion::chat_target::sdk;
use async_trait::async_trait;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_context::agentic_callback::AgenticLogging;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::chat_agentic_loop::{
    ChatContinuation, ChatLoopCall, ChatLoopResult, LoggingHandle as LoopLog, LoopPorts,
    entry::maybe_run_chat_agentic_loop, fake_stream::FakeStreamPort,
};
use betterlite_core::api::response_chat_dispatch::{
    error::BridgeStreamError, input::StreamStamps, port::TypedChunkStream as _, stream::MockStream,
};
use betterlite_logging::logging_failure::FailureClock;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_openai::chat::deployment::Provider as Adapter;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::correlation::ChatStream;
use betterlite_sdk::call_setup::hooks::{
    failure_deployment_hook, pre_call_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

type ChatAnswer = Result<CallOutcome, CallError>;
pub(crate) const CALL: &str = "acompletion";
pub(crate) struct GatewayContinuation {
    pub(crate) target: ChatTarget,
    pub(crate) hooks: SdkHooks,
    pub(crate) deployment: ChatDeployment,
    pub(crate) logging: Option<LoggingHandle>,
    pub(crate) clock: Option<Arc<dyn FailureClock>>,
}
impl GatewayContinuation {
    pub(crate) async fn pre_call(&self, request: &RequestMap) -> Result<RequestMap, CallError> {
        let mut arguments = Cow::Borrowed(request);
        if transport_only_base(&self.deployment, request) {
            arguments.to_mut().shift_remove("api_base");
        }
        self.apply_hooks(arguments).await
    }
    async fn apply_hooks(&self, request: Cow<'_, RequestMap>) -> Result<RequestMap, CallError> {
        let modified = if self.hooks.deployment.is_empty() {
            request.into_owned()
        } else {
            pre_call_deployment_hook(&self.hooks.deployment, &request, CALL).await?
        };
        if let Some(Json::Bool(stream)) = modified.get("stream") {
            self.sync_stream(*stream);
        }
        Ok(modified)
    }
    pub(crate) fn sync_stream(&self, stream: bool) {
        if let Some(handle) = &self.logging {
            let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.stream = Some(stream);
        }
    }
    pub(crate) async fn send(&self, request: RequestMap, attempt: Attempt) -> ChatAnswer {
        let fake = GatewayFakeStream::default();
        let result = Box::pin(self.dispatch(&request, attempt, &fake)).await;
        self.settle(&request, result, &fake).await
    }
    async fn dispatch(
        &self,
        request: &RequestMap,
        attempt: Attempt,
        fake: &GatewayFakeStream,
    ) -> ChatAnswer {
        let mut deployment = self.deployment.clone();
        apply_model(&mut deployment, request);
        let mut dispatch = request.clone();
        let info = dispatch.entry("model_info".to_owned());
        info.or_insert_with(|| model_info(&deployment));
        let provider = Box::pin(ProviderAttempt::new(
            &mut deployment,
            &mut dispatch,
            &self.target.client.calls,
            self.target.rows.defaults.request_timeout,
        ))
        .await
        .map(Arc::new)
        .map_err(|error| error.classify(&deployment.litellm_model))?;
        let context = Context::current_with_value(Arc::clone(&provider));
        let log = self.logging.as_ref().zip(self.clock.clone());
        let sending = sdk::dispatch(&self.target, dispatch, log, attempt, deployment);
        let sent = sending.with_context(context).await;
        self.completion(request, sent, fake, &provider).await
    }
    async fn settle(
        &self,
        request: &RequestMap,
        result: ChatAnswer,
        fake: &GatewayFakeStream,
    ) -> ChatAnswer {
        let hooks = &self.hooks.deployment;
        if let Err(error) = &result {
            failure_deployment_hook(hooks, request, &error.class, CALL).await;
        }
        let Ok(CallOutcome::Response(body)) = result else {
            return result;
        };
        let success = success_deployment_hook(hooks, request, &body, CALL);
        if !fake.0.load(Ordering::Relaxed) {
            return Ok(CallOutcome::Response(success.await?));
        }
        self.sync_stream(true);
        let events = replay(&success.await?, &self.deployment).await;
        let frames = events.map_err(|error| plain_error(&error.to_string()))?;
        Ok(chunks(frames, true))
    }
    async fn completion(
        &self,
        request: &RequestMap,
        outcome: ChatAnswer,
        fake: &GatewayFakeStream,
        provider: &ProviderAttempt,
    ) -> ChatAnswer {
        let Ok(CallOutcome::Response(body)) = &outcome else {
            return outcome;
        };
        let response: Box<RawValue> = converted(body)?;
        if serde_json::from_str::<ChatResponse>(response.get()).is_err() {
            return outcome;
        }
        let kwargs: JsonMap = converted(request)?;
        let log = self.logging.as_ref().map(agentic_log);
        let messages: Vec<_> = converted(request.get("messages"))?;
        let call = ChatLoopCall {
            response: &response,
            model: text(request, "model").unwrap_or(&self.deployment.litellm_model),
            messages: &messages,
            optional_params: &optional_params(&kwargs),
            kwargs: &kwargs,
            logging: log.as_ref().map_or(LoopLog::Absent, LoopLog::Object),
            custom_llm_provider: Provider::slug(&self.deployment),
            stream: matches!(request.get("stream"), Some(Json::Bool(true))),
        };
        // OpenAIChatCompletion runs its provider hooks inside acompletion, so main.py's loop sees their answer
        let followup = ProviderFollowup {
            gateway: self,
            request: &kwargs,
        };
        let hooked = run_provider_hooks(&call, provider, &self.hooks.agentic, &followup).await;
        let result = hooked.map_err(|error| error.classify(call.model))?;
        self.main_loop(call, outcome, fake, result).await
    }
    async fn main_loop(
        &self,
        call: ChatLoopCall<'_>,
        outcome: ChatAnswer,
        fake: &GatewayFakeStream,
        provided: Option<ChatLoopResult>,
    ) -> ChatAnswer {
        let mut input = call;
        let replaced;
        let kept = match provided {
            None => outcome,
            Some(ChatLoopResult::Response(raw)) => {
                replaced = raw;
                input.response = &replaced;
                Ok(CallOutcome::Response(converted(&replaced)?))
            }
            Some(ChatLoopResult::Stream(items)) => {
                return Ok(chunks(converted(items.collect::<Vec<_>>().await)?, false));
            }
        };
        let ports = LoopPorts {
            continuation: self,
            fake_stream: fake,
        };
        let running = maybe_run_chat_agentic_loop(&input, &self.hooks.agentic, &ports);
        let result = running
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        match result {
            None => kept,
            Some(ChatLoopResult::Response(raw)) => Ok(CallOutcome::Response(converted(raw)?)),
            Some(ChatLoopResult::Stream(items)) => {
                Ok(chunks(converted(items.collect::<Vec<_>>().await)?, false))
            }
        }
    }
}
fn agentic_log(handle: &LoggingHandle) -> AgenticLogging {
    let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
    AgenticLogging {
        call_id: Some(state.litellm_call_id.clone()),
        agentic_loop_params: None,
    }
}
fn chunks(model_response: Json, converted_from_mock: bool) -> CallOutcome {
    CallOutcome::ChatStream(ChatStream {
        model_response,
        converted_from_mock,
        json_mode: false,
        additional_headers: AdditionalHeaders::new(),
    })
}
fn model_info(row: &ChatDeployment) -> Json {
    let id = Json::Text(row.model_id.clone());
    let info = RequestMap::from([("id".to_owned(), id)]);
    Json::Object(info)
}
async fn replay(body: &Json, row: &ChatDeployment) -> Result<Json, BridgeStreamError> {
    let chat = serde_json::from_slice(&serde_json::to_vec(body)?)?;
    let stamps = StreamStamps::default();
    let mut source = MockStream::new(chat, Provider::slug(row), &row.litellm_model, stamps);
    let mut events = Vec::new();
    while let Some(chunk) = source.next_chunk().await? {
        events.push(chunk);
    }
    Ok(Json::List(events))
}
fn apply_model(deployment: &mut ChatDeployment, request: &RequestMap) {
    deployment.request_params = DeploymentRequestParams::default();
    if let Some(model) = text(request, "model").filter(|name| *name != deployment.litellm_model) {
        model.clone_into(&mut deployment.litellm_model);
        match &mut deployment.provider {
            Adapter::OpenAi { model: wire } => {
                let name = model.strip_prefix("openai/").unwrap_or(model);
                name.clone_into(wire);
            }
            Adapter::Unsupported { model: wire } => model.clone_into(wire),
        }
    }
}
fn optional_params(kwargs: &JsonMap) -> JsonMap {
    let mut params = kwargs.clone();
    let named = ["model", "messages", "stream", CALL, "deployment_id"];
    params.retain(|name, value| value.get() != "null" && !named.contains(&name.as_str()));
    params
}
#[async_trait]
impl ChatContinuation for GatewayContinuation {
    type Error = CallError;
    async fn complete(
        &self,
        model: &str,
        messages: &[FollowupMessage],
        params: &JsonMap,
        kwargs: &JsonMap,
    ) -> Result<ChatLoopResult, CallError> {
        let mut fields = params.clone();
        fields.extend(kwargs.clone());
        let mut data: RequestMap = converted(fields)?;
        data.insert("messages".to_owned(), converted(messages)?);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        let request = self.apply_hooks(Cow::Owned(data)).await?;
        match Box::pin(self.send(request, Attempt::Call)).await? {
            CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
                Ok(ChatLoopResult::Response(converted(body)?))
            }
            CallOutcome::ChatStream(answer) => {
                let chunks: Vec<Chunk> = converted(&answer.model_response)?;
                Ok(ChatLoopResult::Stream(stream::iter(chunks).boxed()))
            }
        }
    }
}

// Defer MockResponseIterator until the deployment success hooks have seen the whole response.
#[derive(Default)]
struct GatewayFakeStream(AtomicBool);
impl FakeStreamPort for GatewayFakeStream {
    fn wrap_model_response(
        &self,
        response: Box<RawValue>,
        _model: &str,
        _provider: &str,
        _logging: &LoopLog<'_>,
    ) -> ChatLoopResult {
        self.0.store(true, Ordering::Relaxed);
        ChatLoopResult::Response(response)
    }
}

pub(crate) fn provider_request(request: &ChatRequest) -> Cow<'_, ChatRequest> {
    let mut body = Cow::Borrowed(request);
    if let Some(attempt) = Context::current().get::<Arc<ProviderAttempt>>() {
        attempt.prepare(body.to_mut());
    }
    body
}
