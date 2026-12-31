use betterlite_openai::chat::ChatRequest;
use opentelemetry::{Context, context::FutureExt as _};
use std::borrow::Cow;
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_context::agentic_callback::AgenticLogging;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::chat_agentic_loop::{
    ChatContinuation, ChatLoopCall, ChatLoopResult, LoggingHandle as LoopLog, LoopPorts,
    entry::maybe_run_chat_agentic_loop, fake_stream::FakeStreamPort,
};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Adapter};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::stream::chunk::Chunk;
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_setup::hooks::{
    failure_deployment_hook, pre_call_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use futures_util::{StreamExt as _, stream};
use serde_json::value::RawValue;

use super::{SdkHooks, selected::replay};
use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_completion::chat_target::ChatTarget;

type ChatAnswer = Result<CallOutcome, CallError>;
pub(crate) const CALL: &str = "acompletion";

pub(crate) struct GatewayContinuation {
    pub(crate) target: ChatTarget,
    pub(crate) hooks: SdkHooks,
    pub(crate) deployment: ChatDeployment,
    pub(crate) logging: Option<LoggingHandle>,
}
impl GatewayContinuation {
    pub(crate) async fn pre_call(&self, request: &RequestMap) -> Result<RequestMap, CallError> {
        let modified = pre_call_deployment_hook(&self.hooks.deployment, request, CALL).await?;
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
        let mut deployment = self.deployment.clone();
        apply_model(&mut deployment, &request);
        let mut dispatch = request.clone();
        dispatch.entry("model_info".to_owned()).or_insert_with(|| {
            let id = Json::Text(deployment.model_id.clone());
            Json::Object(RequestMap::from([("id".to_owned(), id)]))
        });
        let sent = self
            .target
            .dispatch(dispatch, self.logging.as_ref(), attempt, deployment)
            .with_context(Context::current_with_value(ProviderModel))
            .await;
        self.settle(&request, sent).await
    }
    pub(super) async fn settle(&self, request: &RequestMap, sent: ChatAnswer) -> ChatAnswer {
        let hooks = &self.hooks.deployment;
        let fake = GatewayFakeStream::default();
        let body = match self.completion(request, sent, &fake).await {
            Err(error) => {
                failure_deployment_hook(hooks, request, &error.class, CALL).await;
                return Err(error);
            }
            Ok(CallOutcome::Response(body)) => body,
            Ok(stream @ (CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_))) => {
                return Ok(stream);
            }
        };
        let converted_from_mock = fake.0.load(Ordering::Relaxed);
        if converted_from_mock {
            self.sync_stream(true);
        }
        let answer = success_deployment_hook(hooks, request, &body, CALL).await?;
        if !converted_from_mock {
            return Ok(CallOutcome::Response(answer));
        }
        let events = replay(&answer, &self.deployment)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        Ok(chunks(events, true))
    }
    async fn completion(
        &self,
        request: &RequestMap,
        outcome: ChatAnswer,
        fake: &GatewayFakeStream,
    ) -> ChatAnswer {
        let sent = outcome?;
        let CallOutcome::Response(body) = &sent else {
            return Ok(sent);
        };
        let response: Box<RawValue> = converted(body)?;
        if serde_json::from_str::<ChatResponse>(response.get()).is_err() {
            return Ok(sent);
        }
        let kwargs: JsonMap = converted(request)?;
        let messages: Vec<FollowupMessage> = converted(request.get("messages"))?;
        let log = self.logging.as_ref().map(agentic_log);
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
        let ports = LoopPorts {
            continuation: self,
            fake_stream: fake,
        };
        let result = maybe_run_chat_agentic_loop(&call, &self.hooks.agentic, &ports)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        match result {
            None => Ok(sent),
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
pub(super) fn apply_model(deployment: &mut ChatDeployment, request: &RequestMap) {
    deployment.request_params = DeploymentRequestParams::default();
    if let Some(model) = text(request, "model").filter(|name| *name != deployment.litellm_model) {
        model.clone_into(&mut deployment.litellm_model);
        match &mut deployment.provider {
            Adapter::OpenAi { model: wire } => model
                .strip_prefix("openai/")
                .unwrap_or(model)
                .clone_into(wire),
            Adapter::Unsupported { model: wire } => model.clone_into(wire),
        }
    }
}
fn optional_params(kwargs: &JsonMap) -> JsonMap {
    let mut params = kwargs.clone();
    params.retain(|name, value| {
        value.get() != "null"
            && !matches!(
                name.as_str(),
                "model" | "messages" | "stream" | "acompletion" | "deployment_id"
            )
    });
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
        let request = self.pre_call(&data).await?;
        match self.send(request, Attempt::Call).await? {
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

struct ProviderModel;
pub(crate) fn provider_request(request: &ChatRequest) -> Cow<'_, ChatRequest> {
    let mut body = Cow::Borrowed(request);
    if Context::current().get::<ProviderModel>().is_some() {
        body.to_mut().model = None;
    }
    body
}
