use std::sync::Arc;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use super::SdkHooks;
use super::chat::GatewayContinuation;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::Attempt;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
use crate::routes::chat::Stepped;
use crate::routes::chat::provider_fields::provider_body;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

// A stepped route has already selected a deployment. Keep its slot and cache lookup around the target.
pub(crate) struct Selected {
    hooks: SdkHooks,
    target: ChatTarget,
    logging: LoggingHandle,
    request: RequestMap,
}

pub(crate) async fn select(
    step: &mut Stepped,
    deployment: &ChatDeployment,
) -> Result<Option<Selected>, CallError> {
    let state = &step.server;
    let hooks = SdkHooks::snapshot(&state.sdk_callbacks, &state.shared.proxy_logging)
        .map_err(|error| plain_error(&error.to_string()))?;
    let skills = step.hooked.data.get("_litellm_skills_state");
    if !hooks.configured_chat && skills.is_none() {
        return Ok(None);
    }
    let target = chat_target(state)?;
    let logging = LoggingHandle {
        state: Arc::clone(&step.hooked.logging),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    let gateway = GatewayContinuation {
        target: &target,
        hooks: &hooks,
        deployment,
        logging: Some(&logging),
    };
    let merged = merged_request(step, deployment)?;
    let request = gateway.pre_call(&merged).await?;
    step.hooked.data = transcode(&request).map_err(|error| plain_error(&error.to_string()))?;
    Ok(Some(Selected {
        hooks,
        target,
        logging,
        request,
    }))
}

fn chat_target(state: &ServerState) -> Result<ChatTarget, CallError> {
    let calls = state
        .chat_calls()
        .map_err(|error| plain_error(&error.to_string()))?;
    let rows = RowInputs::new(
        &state.config,
        state.shared.environment.clone(),
        Arc::clone(&calls.executor.model_cost),
        Arc::clone(&state.azure_runtime.composition),
    );
    Ok(ChatTarget {
        client: Arc::new(Client::over_calls(state, calls)),
        rows: Arc::new(rows),
        leg: Leg::Async,
    })
}

fn merged_request(step: &Stepped, deployment: &ChatDeployment) -> Result<RequestMap, CallError> {
    let data = &step.hooked.data;
    let accepted = [
        "metadata",
        "litellm_metadata",
        "litellm_call_id",
        "_litellm_skills_state",
    ];
    let fields = provider_body(data, data, accepted);
    let mut request: RequestMap =
        transcode(&fields).map_err(|error| plain_error(&error.to_string()))?;
    let info = RequestMap::from([("id".to_owned(), Json::Text(deployment.model_id.clone()))]);
    request.insert("model_info".to_owned(), Json::Object(info));
    let model = Json::Text(deployment.litellm_model.clone());
    request.insert("model".to_owned(), model);
    let base = Json::Text(deployment.api_base.clone());
    request.insert("api_base".to_owned(), base);
    request.insert("acompletion".to_owned(), Json::Bool(true));
    Ok(request)
}

impl Selected {
    pub(crate) async fn send(self, deployment: &ChatDeployment) -> Result<CallOutcome, CallError> {
        let gateway = GatewayContinuation {
            target: &self.target,
            hooks: &self.hooks,
            deployment,
            logging: Some(&self.logging),
        };
        gateway.send(self.request, Attempt::Call).await
    }
}
