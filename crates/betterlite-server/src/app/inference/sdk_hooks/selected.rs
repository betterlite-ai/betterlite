use std::sync::Arc;

use betterlite_cache::replay::ReplayError;
use betterlite_core::api::response_chat_dispatch::{
    error::BridgeStreamError, input::StreamStamps, port::TypedChunkStream as _, stream::MockStream,
};
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::skills::wiring::request::SKILLS_STATE_KEY as SKILLS;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::CallResult;
use betterlite_core::operation::chat::{ChatCompletionAnswer, ChatResult, ChatStreamAnswer};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, request_params::merged_request};
use betterlite_openai::chat::{ChatRequest, RequestError};
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use super::SdkHooks;
use super::chat::{GatewayContinuation, apply_model};
use crate::app::inference::chat_stream::DeploymentSlot;
use crate::app::inference::completion_target::Client;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
use crate::routes::chat::{
    PreparedChat, Stepped, cached::replayed_frames, provider_fields::provider_body,
};
use crate::server::chat_setup::entry::RowInputs;
use crate::server::error::ChatCallsError;
use crate::state::sdk_callbacks::error::SdkCallbackError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum AdapterError {
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error(transparent)]
    Calls(#[from] Arc<ChatCallsError>),
    #[error(transparent)]
    Call(#[from] CallError),
    #[error(transparent)]
    Snapshot(#[from] SdkCallbackError),
    #[error(transparent)]
    Fields(#[from] ResponseRewriteError),
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub(crate) struct Selected {
    pub(crate) gateway: GatewayContinuation,
    pub(crate) request: RequestMap,
    pub(crate) cache_data: Object,
}

pub(crate) async fn select(
    prepared: &mut PreparedChat,
    row: &mut ChatDeployment,
    slot: DeploymentSlot,
) -> Result<(), AdapterError> {
    let Some(step) = &mut prepared.stepped else {
        return Ok(());
    };
    let state = &step.server;
    let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging)?;
    let data = &step.hooked.data;
    if !hooks.configured_chat && !data.contains_key(SKILLS) {
        return Ok(());
    }
    let gateway = continuation(step, hooks, row.clone())?;
    let mut args: RequestMap = transcode(&merged_request(row, &prepared.request))?;
    for name in ["metadata", "litellm_metadata", "litellm_call_id", SKILLS] {
        if let Some(value) = data.get(name) {
            args.insert(name.to_owned(), transcode(value)?);
        }
    }
    let id = Json::Text(row.model_id.clone());
    let info = RequestMap::from([("id".to_owned(), id)]);
    args.insert("model_info".to_owned(), Json::Object(info));
    args.insert("model".to_owned(), Json::Text(row.litellm_model.clone()));
    args.insert("api_base".to_owned(), Json::Text(row.api_base.clone()));
    args.insert("acompletion".to_owned(), Json::Bool(true));
    let limits = &state.config.sections.responses_hook_policy.deployments;
    if let Some(limit) = limits.get(slot.0) {
        args.insert("max_agentic_loops".to_owned(), transcode(limit)?);
    }
    let request = gateway.pre_call(&args).await?;
    let mut cache_data = data.clone();
    let wire = request_fields(&args, &request, &mut cache_data)?;
    prepared.request = ChatRequest::parse(&serde_json::to_vec(&wire)?)?;
    prepared.request.retain_stream_usage = prepared.request.stream;
    apply_model(row, &request);
    step.sdk = Some(Box::new(Selected {
        gateway,
        request,
        cache_data,
    }));
    Ok(())
}
fn request_fields(
    args: &RequestMap,
    request: &RequestMap,
    cache: &mut Object,
) -> Result<Object, AdapterError> {
    let fields: Object = transcode(request)?;
    let wire = provider_body(&Object::new(), &fields, []);
    cache.retain(|name, _| !args.contains_key(name) || request.contains_key(name));
    cache.extend(fields);
    Ok(wire)
}
fn continuation(
    step: &Stepped,
    hooks: SdkHooks,
    deployment: ChatDeployment,
) -> Result<GatewayContinuation, AdapterError> {
    let state = &step.server;
    let calls = state.chat_calls()?;
    let rows = RowInputs::new(
        &state.config,
        state.shared.environment.clone(),
        Arc::clone(&calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    let target = ChatTarget {
        client: Arc::new(Client::over_calls(state, calls)),
        rows: Arc::new(rows),
        leg: Leg::Async,
    };
    let logging = LoggingHandle {
        state: Arc::clone(&step.hooked.logging),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    Ok(GatewayContinuation {
        target,
        hooks,
        deployment,
        logging: Some(logging),
    })
}
impl Selected {
    pub(crate) async fn complete(&self, result: CallResult) -> Result<CallResult, DispatchError> {
        let CallResult::Chat(ChatResult::Completion(answer)) = result else {
            return Ok(result);
        };
        self.answer(answer)
            .await
            .map(CallResult::Chat)
            .map_err(|error| DispatchError::Rejected {
                status: 500,
                error_type: "internal_server_error".to_owned(),
                param: None,
                code: "500".to_owned(),
                message: error.to_string(),
            })
    }
    async fn answer(&self, mut answer: ChatCompletionAnswer) -> Result<ChatResult, AdapterError> {
        let body = CallOutcome::Response(serde_json::from_slice(&answer.body)?);
        let sent = self.gateway.settle(&self.request, Ok(body)).await?;
        let response = match sent {
            CallOutcome::ChatStream(stream) => {
                let mut events: Vec<JsonObject> = transcode(&stream.model_response)?;
                for event in &mut events {
                    event.shift_remove("_hidden_params");
                }
                return Ok(ChatResult::Stream(ChatStreamAnswer {
                    body: replayed_frames(&events),
                    upstream_headers: answer.upstream_headers,
                    upstream_time: answer.upstream_time,
                }));
            }
            CallOutcome::Response(value) | CallOutcome::ResponsesStream(value) => value,
        };
        answer.body = serde_json::to_vec(&response)?;
        Ok(ChatResult::Completion(answer))
    }
}
pub(super) async fn replay(body: &Json, row: &ChatDeployment) -> Result<Json, BridgeStreamError> {
    let chat = serde_json::from_slice(&serde_json::to_vec(body)?)?;
    let mut source = MockStream::new(
        chat,
        Provider::slug(row),
        &row.litellm_model,
        StreamStamps::default(),
    );
    let mut events = Vec::new();
    while let Some(chunk) = source.next_chunk().await? {
        events.push(chunk);
    }
    Ok(Json::List(events))
}
