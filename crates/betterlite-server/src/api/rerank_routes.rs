pub mod decode;

mod direct;
mod failure;
mod handler;
mod operations;
mod success;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_core::routes::CallType;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::chat::ChatRequest;

use crate::api::request_intake::IntakeCaller;
use crate::api::request_setup;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::state::ServerState;

use self::direct::DirectRerank;
use self::failure::RerankFailure;

// LiteLLM's add_litellm_data_to_request fills a chat-shaped request; rerank only reads the resulting data
const PLACEHOLDER_REQUEST: &str = r#"{"messages": []}"#;

// request_data carries the parsed body into B1103's intake and setup, preserving every unknown field
pub(crate) trait RerankPreparation: Send + Sync {
    fn prepare(&self, caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, RerankFailure>;
}

// The hook surface LiteLLM's rerank route awaits; B8399 swaps its ProxyLogging in later
#[async_trait]
pub(crate) trait RerankHooks: Send + Sync {
    async fn pre_call_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: RequestData,
        call_type: CallType,
    ) -> Result<RequestData, ProxyHookError>;

    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &RequestData,
        failure: &RerankFailure,
    ) -> Option<HttpException>;

    async fn update_request_status(&self, call_id: &str, status: RequestStatus);
}

// LiteLLM's route_request with route_type="arerank": B8636 supplies the model-list router later
#[async_trait]
pub(crate) trait RerankRouter: Send + Sync {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException>;
}

#[derive(Clone)]
pub(crate) struct RerankRouteState {
    pub(crate) preparation: Arc<dyn RerankPreparation>,
    pub(crate) hooks: Arc<dyn RerankHooks>,
    pub(crate) sdk: Arc<dyn RerankRouter>,
    pub(crate) router: Option<Arc<dyn RerankRouter>>,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) limits: ApiLimits,
}

pub(crate) fn routes(
    state: &Arc<ServerState>,
    optional_router: Option<Arc<dyn RerankRouter>>,
) -> Router {
    let preparation: Arc<dyn RerankPreparation> = Arc::new(ProxyPreparation {
        server: Arc::clone(state),
    });
    let sdk: Arc<dyn RerankRouter> = Arc::new(DirectRerank::from_server(state));
    let route_state = RerankRouteState {
        preparation,
        hooks: Arc::new(PassThroughHooks),
        sdk,
        router: optional_router,
        detailed_timing: state.config.sections.detailed_timing,
        limits: ApiLimits::default(),
    };
    let app = Router::new()
        .route("/v2/rerank", post(handler::rerank))
        .route("/v1/rerank", post(handler::rerank))
        .route("/rerank", post(handler::rerank));
    app.with_state(route_state)
}

struct ProxyPreparation {
    server: Arc<ServerState>,
}

impl RerankPreparation for ProxyPreparation {
    fn prepare(&self, caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, RerankFailure> {
        let original = serde_json::from_str::<ChatRequest>(PLACEHOLDER_REQUEST)
            .map_err(|error| RerankFailure::internal(&error))?;
        let outcome = request_setup::prepare(&self.server, caller, &original, body)
            .map_err(RerankFailure::from_intake)?;
        Ok(outcome.result.data)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PassThroughHooks;

#[async_trait]
impl RerankHooks for PassThroughHooks {
    async fn pre_call_hook(
        &self,
        _key: &UserAPIKeyAuth,
        data: RequestData,
        _call_type: CallType,
    ) -> Result<RequestData, ProxyHookError> {
        Ok(data)
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: &RequestData,
        _failure: &RerankFailure,
    ) -> Option<HttpException> {
        None
    }

    async fn update_request_status(&self, _call_id: &str, _status: RequestStatus) {}
}
