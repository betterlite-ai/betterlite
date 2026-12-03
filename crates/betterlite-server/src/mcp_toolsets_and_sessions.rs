use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::error_handling::HandleErrorLayer;
use axum::http::StatusCode;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;
use tower::ServiceBuilder;
use tower::timeout::TimeoutLayer;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::json_error;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::ManagementSpanDeps;

use self::error::RouteError;

pub(crate) mod error;
pub mod models;
pub(crate) mod ports;

mod audit;
mod session;
mod toolset;

mod tests;

// The deadline both routers put on one request, the same bound the health routes carry
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// LiteLLM mounts the MCP router at /v1/mcp, so every path carries the whole prefix
pub(crate) const SESSIONS_PATH: &str = "/v1/mcp/sessions";
pub(crate) const TOOLSET_PATH: &str = "/v1/mcp/toolset";
pub(crate) const TOOLSET_DETAIL_PATH: &str = "/v1/mcp/toolset/{toolset_id}";

// get_prisma_client_or_throw's message on every toolset route
pub(crate) const DATABASE_MESSAGE: &str =
    "Database not connected. Connect a database to your proxy";

const GET_SESSIONS: &str = "get_mcp_gateway_sessions";
const TERMINATE_SESSIONS: &str = "delete_mcp_gateway_sessions";

// The management span hooks and the V2 flag the mounting task injects; no hooks means no span is sent
#[derive(Clone, Default)]
pub(crate) struct SpanEffects {
    pub(crate) hooks: Option<Arc<dyn ports::ManagementSpanHooks>>,
    pub(crate) otel_v2_enabled: bool,
}

// The live server span of the request, inserted by the mount's tracing layer; it becomes the management span's parent
#[derive(Clone)]
pub struct RequestParentSpan(pub LiveSpan);

// The database handle and the three ports the five toolset routes read; B8701 builds this once
#[derive(Clone)]
pub struct ToolsetState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) store: Arc<dyn ports::McpToolsetStore>,
    pub(crate) cache: Arc<dyn ports::ToolsetCacheInvalidator>,
    pub(crate) grants: Arc<dyn ports::GrantedToolsetIds>,
    pub(crate) span: SpanEffects,
}

// The report and terminate ports the two session routes read; B9950 builds this over its registry
#[derive(Clone)]
pub struct SessionState {
    pub(crate) report: Arc<dyn ports::SessionReport>,
    pub(crate) terminate: Arc<dyn ports::SessionTermination>,
    pub(crate) span: SpanEffects,
}

// B865's wrapper around one handler: the injected span hooks and the request's parent span, no alert, no key eviction
pub(crate) fn manage<'handler, R, Call, Fut>(
    span: SpanEffects,
    parent_otel_span: Option<&'handler LiveSpan>,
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
        let body_auth = auth.clone();
        let body_settings = RequestBodySettings::default();
        let limits = ApiLimits::default();
        let effects = NoEffects;
        let configured = span.hooks.is_some();
        let injected = ports::InjectedSpan::new(span.hooks);
        let deps = ManagementDeps {
            alert: Option::<&NoEffects>::None,
            span: ManagementSpanDeps {
                transport: configured.then_some(&injected),
                otel_v2_enabled: span.otel_v2_enabled,
                body_settings: &body_settings,
                limits: &limits,
            },
            cache: &effects,
            default_auth: &auth,
            clock: Arc::new(SystemClock),
        };
        let call = ManagementCall {
            function_name,
            request_kwargs: JsonObject::new(),
            data: None,
            user_api_key_dict: source_key.as_ref(),
            parent_otel_span,
            http_request: None,
        };
        // the wrapper future is past clippy's 16 KiB limit, so it lives on the heap here
        Box::pin(management_endpoint_wrapper(
            call,
            deps,
            managed_handler(body, body_auth),
        ))
        .await
    })
}

// The handler as B865's wrapper takes it: the facts a failure span logs, and the error it rethrows
async fn managed_handler<T, Call, Fut>(
    body: Call,
    auth: UserAPIKeyAuth,
) -> Result<T, ManagementFailure<RouteError>>
where
    T: Send,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send,
    Fut: Future<Output = Result<T, RouteError>> + Send,
{
    body(auth).await.map_err(|error| {
        let exception = error.facts();
        ManagementFailure { exception, error }
    })
}

// the five toolset routes, mounted by B8701 before the live transport exists
pub fn toolset_routes(state: ToolsetState) -> Router {
    with_request_timeout(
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
            .with_state(state),
    )
}

// GET and DELETE /v1/mcp/sessions, mounted by B9950 over its SessionRegistry
pub fn session_routes(state: SessionState) -> Router {
    let sessions =
        get(session::get::get_mcp_gateway_sessions).delete(session::delete_mcp_gateway_sessions);
    with_request_timeout(
        Router::new()
            .route(SESSIONS_PATH, sessions)
            .with_state(state),
    )
}

// A body still arriving or a port that never answers ends at the deadline, never at the worker's leisure
fn with_request_timeout(router: Router) -> Router {
    router.layer(
        ServiceBuilder::new()
            .layer(HandleErrorLayer::new(|_: tower::BoxError| async {
                json_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "request timed out",
                    "invalid_request_error",
                    "408",
                )
            }))
            .layer(TimeoutLayer::new(REQUEST_TIMEOUT)),
    )
}
