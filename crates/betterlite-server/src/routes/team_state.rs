use std::future::Future;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_alerts::key_event::KeyEventAlerts;
use betterlite_server_management::team_fields::validation::TeamMetadataSchemaRegistry;
use betterlite_server_management::team_request_contracts::metadata::TeamMetadataFieldSchema;
use betterlite_server_management::team_state::error::{TeamStateBody, TeamStateError};
use betterlite_server_management::team_state::metadata::metadata_schema as read_metadata_schema;
use serde::Serialize;

use crate::alerting::bindings::ports::RuntimeAlertSender;
use crate::alerting::runtime::AlertRuntime;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::data::ManagementData;
use crate::management_effects::eviction::ManagementCacheEviction;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::management_payload::alerts::ManagementAlertTransport;
use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::state::ServerState;
use crate::state::creation_defaults::CreationDefaults;
use betterlite_logging::logging_metadata::exception::failure_facts;

use self::live::LiveDeps;

mod caches;
mod handlers;
mod live;

#[path = "team_state/tests.rs"]
mod tests;

// The five routes' production collaborators, resolved once when the router is built
#[derive(Clone)]
pub(crate) struct TeamStateRoutes {
    live: Arc<LiveDeps>,
    metadata: Arc<TeamMetadataSchemaRegistry>,
    // list_available_teams reads default_internal_user_params.available_teams per call, which a stored row sets
    defaults: Arc<CreationDefaults>,
}

// team_endpoints.py serves these five management routes behind user_api_key_auth
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let metadata = TeamMetadataSchemaRegistry::default();
    metadata.set(
        state
            .config
            .sections
            .team_fields
            .schema
            .iter()
            .map(TeamMetadataFieldSchema::from)
            .collect(),
    );
    let routes = TeamStateRoutes {
        live: Arc::new(LiveDeps::resolve(state)),
        metadata: Arc::new(metadata),
        defaults: Arc::clone(&state.creation_defaults),
    };
    Router::new()
        .route("/team/{team_id}/members/me", get(handlers::team_state_get))
        .route("/team/block", post(handlers::set_block))
        .route("/team/unblock", post(handlers::set_block))
        .route(
            "/team/metadata_schema",
            get(|State(state_routes): State<TeamStateRoutes>| async move {
                Json(read_metadata_schema(&state_routes.metadata))
            }),
        )
        .route("/team/available", get(handlers::team_state_get))
        .with_state(routes)
}

// B865's wrapper around one team handler: the runtime's alert transport, with no span hooks or key cache
pub(crate) async fn manage<'call, R, Call, Fut>(
    runtime: Arc<AlertRuntime>,
    caller: Option<Extension<AuthContext>>,
    function_name: &'static str,
    data: Option<&'call ManagementData<'call>>,
    body: Call,
) -> Result<R, TeamStateError>
where
    R: Serialize + Send + Sync,
    Call: FnOnce(UserAPIKeyAuth) -> Fut + Send,
    Fut: Future<Output = Result<R, TeamStateError>> + Send,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())
        .map_err(|_error| TeamStateError::internal())?;
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let alerts = KeyEventAlerts {
        sender: RuntimeAlertSender { runtime },
    };
    let quiet = no_effect_deps(&body_settings, &limits, &effects, &auth);
    let deps = ManagementDeps {
        alert: Some(&alerts),
        span: quiet.span,
        cache: quiet.cache,
        default_auth: quiet.default_auth,
        clock: quiet.clock,
    };
    let handler = body(auth.clone());
    let call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data,
        user_api_key_dict: source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    wrap(deps, call, handler).await
}

// The wrapper call itself, generic over the transports so a test can inject the recording ones
pub(crate) async fn wrap<'call, R, Alert, Span, Cache, Handler>(
    deps: ManagementDeps<'call, Alert, Span, Cache>,
    call: ManagementCall<'call>,
    handler: Handler,
) -> Result<R, TeamStateError>
where
    R: Serialize + Send + Sync,
    Alert: ManagementAlertTransport + Sync,
    Span: ManagementSpanTransport + Sync,
    Cache: ManagementCacheEviction + Sync,
    Handler: Future<Output = Result<R, TeamStateError>> + Send,
{
    // the wrapper future is past clippy's size limit, so it lives on the heap here
    let wrapped =
        management_endpoint_wrapper(call, deps, async move { handler.await.map_err(failure) });
    Box::pin(wrapped).await
}

// The failure facts LiteLLM's wrapper logs: an HTTPException carries its status, a plain Exception none
fn failure(error: TeamStateError) -> ManagementFailure<TeamStateError> {
    let status = error.status;
    let class = if status == StatusCode::INTERNAL_SERVER_ERROR {
        "Exception"
    } else {
        "HTTPException"
    };
    let message = match &error.body {
        TeamStateBody::DetailError { detail } => detail.error.clone(),
        TeamStateBody::DetailText { detail } => detail.clone(),
        TeamStateBody::Internal { error: internal } => internal.message.clone(),
    };
    let exception = failure_facts(class, message, Some(status.as_u16()));
    ManagementFailure { exception, error }
}
