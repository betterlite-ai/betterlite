use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

use self::error::RouteError;

pub(crate) mod error;
pub(crate) mod models;
pub(crate) mod ports;

mod audit;
mod session;
mod toolset;

#[cfg(test)]
mod tests;

// LiteLLM mounts the MCP router at /v1/mcp, so every path carries the whole prefix
pub(crate) const SESSIONS_PATH: &str = "/v1/mcp/sessions";
pub(crate) const TOOLSET_PATH: &str = "/v1/mcp/toolset";
pub(crate) const TOOLSET_DETAIL_PATH: &str = "/v1/mcp/toolset/{toolset_id}";

// get_prisma_client_or_throw's message on every toolset route
pub(crate) const DATABASE_MESSAGE: &str =
    "Database not connected. Connect a database to your proxy";

const GET_SESSIONS: &str = "get_mcp_gateway_sessions";
const TERMINATE_SESSIONS: &str = "delete_mcp_gateway_sessions";

// The database handle and the three ports the five toolset routes read; B8701 builds this once
#[derive(Clone)]
pub struct ToolsetState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) store: Arc<dyn ports::McpToolsetStore>,
    pub(crate) cache: Arc<dyn ports::ToolsetCacheInvalidator>,
    pub(crate) grants: Arc<dyn ports::GrantedToolsetIds>,
}

// The report and terminate ports the two session routes read; B9950 builds this over its registry
#[derive(Clone)]
pub struct SessionState {
    pub(crate) report: Arc<dyn ports::SessionReport>,
    pub(crate) terminate: Arc<dyn ports::SessionTermination>,
}

// B865's wrapper around one handler: these routes send no alert and no span, and evict no cached key
pub(crate) fn manage<'handler, R, Call, Fut>(
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    body: Call,
) -> Pin<Box<dyn Future<Output = Result<R, RouteError>> + Send + 'handler>>
where
    R: Serialize + Send + Sync + 'handler,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send + 'handler,
    Fut: Future<Output = Result<R, RouteError>> + Send + 'handler,
{
    Box::pin(async move {
        let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
        let auth = default_management_auth(source_key.as_ref()).map_err(RouteError::DefaultAuth)?;
        let limits = ApiLimits::default();
        let body_settings = RequestBodySettings::default();
        let effects = NoEffects;
        let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span: None,
            http_request: None,
        };
        let body_auth = auth.clone();
        // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
        let wrapped =
            management_endpoint_wrapper::<R, RouteError, _, NoEffects, NoEffects, NoEffects>(
                call,
                deps,
                async move {
                    body(body_auth).await.map_err(|error| {
                        let exception = error.facts();
                        ManagementFailure { exception, error }
                    })
                },
            );
        Box::pin(wrapped).await
    })
}

// The five toolset routes, mounted by B8701 before the live transport exists
pub fn toolset_routes(state: ToolsetState) -> Router {
    Router::new()
        .route(
            TOOLSET_PATH,
            get(toolset::fetch_mcp_toolsets)
                .post(toolset::add_mcp_toolset)
                .put(toolset::update::edit_mcp_toolset),
        )
        .route(
            TOOLSET_DETAIL_PATH,
            get(toolset::detail::fetch_mcp_toolset).delete(toolset::delete::remove_mcp_toolset),
        )
        .with_state(state)
}

// GET and DELETE /v1/mcp/sessions, mounted by B9950 over its SessionRegistry
pub fn session_routes(state: SessionState) -> Router {
    let sessions =
        get(session::get::get_mcp_gateway_sessions).delete(session::delete_mcp_gateway_sessions);
    Router::new()
        .route(SESSIONS_PATH, sessions)
        .with_state(state)
}
