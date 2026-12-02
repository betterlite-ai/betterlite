use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{
    Compaction, ErrorStamps, PromptManagement, ReasoningSteps, RouterMetrics, Schedulers,
};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, RouterError, RouterService,
};
use betterlite_sdk::router_generic::ports::{
    EndpointModels, FallbackControls, GenericProviders, RefusalChecks,
};
use chrono::{DateTime, FixedOffset};

// B017's two stamps: the deployment's id and its num_retries override.
pub(crate) struct DeploymentStamps;

impl ErrorStamps for DeploymentStamps {
    fn stamp(&self, error: &mut RouterError, deployment: &Deployment, _request: &RequestMap) {
        if error.num_retries.is_none()
            && let Some(Json::Number(number)) = deployment.litellm_params.get("num_retries")
        {
            error.num_retries = number.as_i64();
        }
        if error.failed_deployment_id.is_none()
            && let Some(Json::Text(id)) = deployment.model_info.get("id")
        {
            error.failed_deployment_id = Some(id.clone());
        }
    }
}

// B323 owns the reasoning steps; the bridge passes the deployment's own params through.
pub(crate) struct DeploymentReasoning;

impl ReasoningSteps for DeploymentReasoning {
    fn drop_effort(&self, _deployment: &Deployment, _model: &str, _request: &mut RequestMap) {}

    fn params(&self, deployment: &Deployment, _request: &RequestMap) -> JsonObject {
        deployment.litellm_params.clone()
    }
}

// B336's compact_to_fit is not built, so the request passes through unchanged.
pub(crate) struct NoCompaction;

#[async_trait]
impl Compaction for NoCompaction {
    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
        _surface: &str,
    ) -> Result<RequestMap, RouterError> {
        Ok(request)
    }
}

// B346's priority queue is not built; the queued call runs at once.
pub(crate) struct DirectScheduler;

#[async_trait]
impl Schedulers for DirectScheduler {
    async fn schedule(
        &self,
        request: RequestMap,
        _priority: i64,
        call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        call.call(request).await
    }
}

// B397's service hooks record nothing in a Python session.
pub(crate) struct NoMetrics;

impl RouterMetrics for NoMetrics {
    fn service_success(
        &self,
        _service: RouterService,
        _start: DateTime<FixedOffset>,
        _end: DateTime<FixedOffset>,
    ) {
    }

    fn track_deployment(&self, _deployment: &Deployment) {}
}

// B8466's prompt management is not built, so no model is one.
pub(crate) struct NoPrompts;

#[async_trait]
impl PromptManagement for NoPrompts {
    fn is_prompt_management_model(&self, _model: &str) -> bool {
        false
    }

    async fn factory(&self, _request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        Err(RouterError::from("prompt management is not available"))
    }
}

// B014's provider_for_generic_call: the deployment's own provider, else the model's prefix.
pub(crate) struct DeploymentProvider;

impl GenericProviders for DeploymentProvider {
    fn provider(&self, litellm_params: &JsonObject) -> Option<String> {
        if let Some(Json::Text(provider)) = litellm_params.get("custom_llm_provider") {
            return Some(provider.clone());
        }
        match litellm_params.get("model") {
            Some(Json::Text(model)) => model
                .split_once('/')
                .map(|(provider, _rest)| provider.to_owned()),
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => None,
        }
    }
}

// B401's endpoint rewrite is not built; the endpoint passes through unchanged.
pub(crate) struct PassThroughEndpoints;

impl EndpointModels for PassThroughEndpoints {
    fn rewrite(
        &self,
        endpoint: &str,
        _model: &str,
        _model_name: &str,
        _request: &RequestMap,
    ) -> String {
        endpoint.to_owned()
    }
}

// B398's per-request fallback controls are not built.
pub(crate) struct NoFallbackControls;

impl FallbackControls for NoFallbackControls {
    fn controls(&self, _request: &RequestMap) -> JsonObject {
        JsonObject::new()
    }
}

// B399's refusal gate: the bridge raises no refusal of its own.
pub(crate) struct NoRefusalChecks;

impl RefusalChecks for NoRefusalChecks {
    fn raises(
        &self,
        _function_name: &str,
        _model: &str,
        _response: &Json,
        _request: &RequestMap,
    ) -> bool {
        false
    }
}
