use async_trait::async_trait;
use betterlite_anthropic::{
    cache_aware_routing::{deployment::PredictionDeployment, services::PredictionServices},
    count_tokens::handler::{AnthropicCountTokensHandler, CountTokensTransport},
};
use betterlite_auth::{
    auth_model_patterns::decision::ModelAccessContext,
    auth_request_models::catalog::{DeploymentRecord, ModelCatalog},
    entity_model_access::resolved::ResolvedDeps,
    resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_core::{
    api::request_destination::RequestData,
    cost::prompt_cache_scenarios::prompt_cache_prediction::LoggerTransforms,
};
use betterlite_models::resolution::ResolutionContext;
use betterlite_rate_limit::pre_call_hook::{
    PreCallHookError, RateLimitPreCallHook, RequestCapacityGuard,
};

pub trait PredictionHost: Send + Sync {
    type Transport: CountTokensTransport;
    fn catalog(&self) -> Option<&dyn ModelCatalog>;
    fn deployment(&self, record: &DeploymentRecord) -> Option<PredictionDeployment<'_>>;
    fn access_context(&self) -> ModelAccessContext<'_>;
    fn access_dependencies(&self) -> ResolvedDeps<'_>;
    fn transforms(&self) -> Vec<LoggerTransforms<'_>>;
    fn resolution(&self) -> ResolutionContext<'_>;
    fn services<'services>(
        &'services self,
        resolution: &'services ResolutionContext<'services>,
    ) -> PredictionServices<'services>;
    fn counter(&self) -> &AnthropicCountTokensHandler<Self::Transport>;
    fn limiter(&self) -> Option<&dyn Capacity>;
}

pub trait Slot: Send {}
impl Slot for RequestCapacityGuard {}

#[async_trait]
pub trait Capacity: Send + Sync {
    async fn acquire(
        &self,
        caller: &UserAPIKeyAuth,
        model: &str,
        data: &RequestData,
    ) -> Result<Box<dyn Slot>, PreCallHookError>;
}

#[async_trait]
impl Capacity for RateLimitPreCallHook {
    async fn acquire(
        &self,
        caller: &UserAPIKeyAuth,
        model: &str,
        data: &RequestData,
    ) -> Result<Box<dyn Slot>, PreCallHookError> {
        let guard = self.request_capacity(caller, model, Some(data)).await?;
        Ok(Box::new(guard))
    }
}
