pub mod decode;

pub(crate) mod cached;
pub(crate) mod direct;
pub(crate) mod failure;
pub(crate) mod handler;
mod live_identity;
mod operations;
pub(crate) mod success;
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
use betterlite_core::api::user_router_ports::UserRouterPorts;
use betterlite_core::routes::CallType;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use tokio::sync::OnceCell;

use crate::api::request_setup::{RoutePreparation, ServerPreparation};
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::user_router::UserRouterSource;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::state::ServerState;

use self::direct::DirectRerank;
use self::failure::RerankFailure;

// The hook surface LiteLLM's rerank route awaits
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

// The direct SDK call skips proxy model planning.
#[async_trait]
pub(crate) trait RerankRouter: Send + Sync {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException>;
}

// The user router needs the authenticated key on every fallback, independently of request metadata.
#[async_trait]
pub(crate) trait UserRerank: Send + Sync {
    async fn arerank(
        &self,
        args: AsyncRerankArgs,
        caller: &UserAPIKeyAuth,
    ) -> Result<RerankResponse, RerankException>;
}

// LiteLLM's route_request with route_type="arerank" over the router; the caller's role picks the team public model branch
#[async_trait]
pub(crate) trait RerankRouting: Send + Sync {
    async fn route(
        &self,
        args: AsyncRerankArgs,
        is_proxy_admin: bool,
    ) -> Result<RerankResponse, RerankFailure>;
}

#[derive(Clone)]
pub(crate) struct RerankRouteState {
    pub(crate) preparation: Arc<dyn RoutePreparation>,
    pub(crate) hooks: Arc<dyn RerankHooks>,
    pub(crate) sdk: Arc<dyn RerankRouter>,
    pub(crate) user_router: Arc<dyn UserRouterPorts<dyn UserRerank>>,
    pub(crate) mock_allowed: bool,
    pub(crate) router: Option<Arc<dyn RerankRouting>>,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) limits: ApiLimits,
    // the response cache for the no-router branch; a route test without a server has none
    pub(crate) cache: Option<RerankCache>,
}

// the route state holds no server, so the cache step keeps the one it is built from
#[derive(Clone)]
pub(crate) struct RerankCache {
    pub(crate) slot: CacheStepSlot,
    pub(crate) server: Arc<ServerState>,
    // the SDK call whose own object logs a hit
    pub(crate) direct: Arc<DirectRerank>,
}

pub(crate) fn routes(
    state: &Arc<ServerState>,
    optional_router: Option<Arc<dyn RerankRouting>>,
) -> Router {
    let preparation: Arc<dyn RoutePreparation> = Arc::new(ServerPreparation {
        server: Arc::clone(state),
    });
    let direct = Arc::new(DirectRerank::from_server(state));
    let sdk: Arc<dyn RerankRouter> = Arc::<DirectRerank>::clone(&direct);
    let route_state = RerankRouteState {
        preparation,
        hooks: HandlerHooks::from_server(state),
        sdk,
        user_router: Arc::new(UserRouterSource {
            state: Arc::clone(state),
        }),
        mock_allowed: state.config.sections.mock_testing_params.allowed,
        router: optional_router,
        detailed_timing: state.config.sections.detailed_timing,
        limits: ApiLimits::default(),
        cache: Some(RerankCache {
            slot: Arc::new(OnceCell::new()),
            server: Arc::clone(state),
            direct,
        }),
    };
    let app = Router::new()
        .route("/v2/rerank", post(handler::rerank))
        .route("/v1/rerank", post(handler::rerank))
        .route("/rerank", post(handler::rerank));
    app.with_state(route_state)
}
