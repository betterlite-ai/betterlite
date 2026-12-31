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
use betterlite_core::api::response_id_traversal::response_id::transcode;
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
    failure_deployment_hook, pre_call_deployment_hook, run_success_hook_on_stream,
    success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use futures_util::{StreamExt as _, stream};
use serde_json::value::{RawValue, to_raw_value};

use super::SdkHooks;
use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::router_completion::chat_target::ChatTarget;

pub(super) const CALL: &str = "acompletion";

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

    fn sync_stream(&self, stream: bool) {
        if let Some(handle) = &self.logging {
            let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.stream = Some(stream);
        }
    }

    pub(crate) async fn send(
        &self,
        request: RequestMap,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let mut deployment = self.deployment.clone();
        deployment.request_params = DeploymentRequestParams::default();
        if let Some(model) =
            text(&request, "model").filter(|name| *name != deployment.litellm_model)
        {
            model.clone_into(&mut deployment.litellm_model);
            match &mut deployment.provider {
                Adapter::OpenAi { model: wire } => model
                    .strip_prefix("openai/")
                    .unwrap_or(model)
                    .clone_into(wire),
                Adapter::Unsupported { model: wire } => model.clone_into(wire),
            }
        }
        let mut dispatch = request.clone();
        dispatch.entry("model_info".to_owned()).or_insert_with(|| {
            let id = Json::Text(deployment.model_id.clone());
            Json::Object(RequestMap::from([("id".to_owned(), id)]))
        });
        let sent = self
            .target
            .dispatch(dispatch, self.logging.as_ref(), attempt, deployment)
            .await;
        self.settle(&request, sent).await
    }

    pub(super) async fn settle(
        &self,
        request: &RequestMap,
        sent: Result<CallOutcome, CallError>,
    ) -> Result<CallOutcome, CallError> {
        let result = match sent {
            Ok(answer) => self.completion(request, answer).await,
            Err(error) => Err(error),
        };
        let hooks = &self.hooks.deployment;
        match result {
            Err(error) => {
                failure_deployment_hook(hooks, request, &error.class, CALL).await;
                Err(error)
            }
            Ok(CallOutcome::Response(body)) => {
                let answer = success_deployment_hook(hooks, request, &body, CALL).await?;
                Ok(CallOutcome::Response(answer))
            }
            Ok(mut other @ (CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_))) => {
                self.sync_stream(true);
                run_success_hook_on_stream(hooks, &mut other, request, CALL).await?;
                Ok(other)
            }
        }
    }

    async fn completion(
        &self,
        request: &RequestMap,
        sent: CallOutcome,
    ) -> Result<CallOutcome, CallError> {
        let CallOutcome::Response(body) = &sent else {
            return Ok(sent);
        };
        let response = to_raw_value(body).map_err(|error| plain_error(&error.to_string()))?;
        if serde_json::from_str::<ChatResponse>(response.get()).is_err() {
            return Ok(sent);
        }
        let kwargs: JsonMap =
            transcode(request).map_err(|error| plain_error(&error.to_string()))?;
        let messages: Vec<FollowupMessage> =
            transcode(&request.get("messages")).map_err(|error| plain_error(&error.to_string()))?;
        let log = self.logging.as_ref().map(|handle| {
            let state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            AgenticLogging {
                call_id: Some(state.litellm_call_id.clone()),
                agentic_loop_params: None,
            }
        });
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
        self.looped(&call, sent).await
    }

    async fn looped(
        &self,
        call: &ChatLoopCall<'_>,
        sent: CallOutcome,
    ) -> Result<CallOutcome, CallError> {
        let fake = GatewayFakeStream::default();
        let ports = LoopPorts {
            continuation: self,
            fake_stream: &fake,
        };
        let result = maybe_run_chat_agentic_loop(call, &self.hooks.agentic, &ports)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        let converted_from_mock = fake.0.load(Ordering::Relaxed);
        let model_response = match result {
            None => return Ok(sent),
            Some(ChatLoopResult::Response(raw)) => {
                let body = serde_json::from_str(raw.get())
                    .map_err(|error| plain_error(&error.to_string()))?;
                if !converted_from_mock {
                    return Ok(CallOutcome::Response(body));
                }
                body
            }
            Some(ChatLoopResult::Stream(chunks)) => {
                let batch: Vec<_> = chunks.collect().await;
                transcode(&batch).map_err(|error| plain_error(&error.to_string()))?
            }
        };
        Ok(CallOutcome::ChatStream(ChatStream {
            model_response,
            converted_from_mock,
            json_mode: false,
            additional_headers: AdditionalHeaders::new(),
        }))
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
        let mut data: RequestMap =
            transcode(&fields).map_err(|error| plain_error(&error.to_string()))?;
        let patched = transcode(messages).map_err(|error| plain_error(&error.to_string()))?;
        data.insert("messages".to_owned(), patched);
        data.insert("model".to_owned(), Json::Text(model.to_owned()));
        let request = self.pre_call(&data).await?;
        match self.send(request, Attempt::Call).await? {
            CallOutcome::Response(body) | CallOutcome::ResponsesStream(body) => {
                let raw = to_raw_value(&body).map_err(|error| plain_error(&error.to_string()))?;
                Ok(ChatLoopResult::Response(raw))
            }
            CallOutcome::ChatStream(answer) => {
                let chunks: Vec<Chunk> = transcode(&answer.model_response)
                    .map_err(|error| plain_error(&error.to_string()))?;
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
