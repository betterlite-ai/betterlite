use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::error_body::denial_response;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_update::changed_by::changed_by;
use betterlite_server_management::key_update::error::caught;
use betterlite_server_management::key_update::run;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use super::checks::Checks;
use super::effects::ProductionEffects;
use super::support::failure;
use super::wiring::{UpdateState, empty_registry, limit_reads, stored_cipher};
use crate::auth::auth_identity::AuthContext;
use crate::cost_estimate_route::deployments::DeploymentSet;
use crate::error_body::{AuthenticationFailure, ModelError, authentication_error};
use crate::key_fields::decode::decode_key_request;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;

const UPDATE_PATH: &str = "/key/update";
const FUNCTION_NAME: &str = "update_key_fn";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";

#[cfg_attr(test, mutants::skip)]
pub(super) fn mount(state: Arc<UpdateState>) -> Router {
    Router::new()
        .route(UPDATE_PATH, post(update))
        .with_state(state)
}

#[cfg_attr(test, mutants::skip)]
async fn update(
    State(state): State<Arc<UpdateState>>,
    (context, Extension(tasks), headers): (
        Option<Extension<AuthContext>>,
        Extension<TaskTracker>,
        HeaderMap,
    ),
    body: Bytes,
) -> Response {
    Box::pin(respond(&state, context, &tasks, &headers, &body)).await
}

// POST /key/update as update_key_fn runs it: the caller, the resolved key row, then the effects in source order.
#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &Arc<UpdateState>,
    context: Option<Extension<AuthContext>>,
    tasks: &TaskTracker,
    headers: &HeaderMap,
    body: &Bytes,
) -> Response {
    let Some((auth, principal)) = authenticate(context) else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let data = match request_from_body(body) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let header = headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok());
    let caller = match CreateCaller::from_auth(&auth) {
        Ok(caller) => caller,
        Err(error) => return proxy_response(caught(failure(error.to_string()))),
    };
    match run_update(state, &auth, &principal, &caller, tasks, header, data).await {
        Ok(row) => Json(row).into_response(),
        Err(response) => response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn run_update(
    state: &Arc<UpdateState>,
    auth: &UserAPIKeyAuth,
    principal: &Principal,
    caller: &CreateCaller,
    tasks: &TaskTracker,
    header: Option<&str>,
    data: UpdateKeyRequest,
) -> Result<Row, Response> {
    let runtime = state.server.auth_key_lookup.runtime();
    let availability = Availability::default();
    let prisma = state.database.as_deref().map(|store| PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    });
    let cipher = stored_cipher(state.server.as_ref());
    let registry = empty_registry();
    let mcp_rows = prisma.and_then(|client| {
        McpTableStore::new(Some(client), redis_config_change_publisher(None)).ok()
    });
    let models = prisma.map(|client| {
        ModelRepository::new(
            Some(client),
            redis_config_change_publisher(None),
            None,
            stored_cipher(state.server.as_ref()),
        )
    });
    let deployments = DeploymentSet::from_config(&state.server.config)
        .inspect_err(|error| {
            tracing::warn!(%error, "the configured deployments could not be indexed for a key update");
        })
        .ok();
    let reads = state
        .database
        .as_deref()
        .map(|store| limit_reads(state.server.as_ref(), store, tasks));
    let checks = Checks {
        store: state.database.as_deref(),
        teams: &state.teams,
        access: state.access.as_ref(),
        reads: reads.as_ref(),
        prisma,
        registry: &registry,
        mcp_rows: mcp_rows.as_ref(),
        aliases: state
            .server
            .config
            .sections
            .pre_call
            .model_alias_map
            .clone(),
        max_recurse_depth: state.server.auth_model_patterns.max_recurse_depth,
    };
    let loaded = state.loaded_hooks().await;
    let effects = ProductionEffects {
        state: state.server.as_ref(),
        store: state.database.as_deref(),
        prisma,
        caller,
        auth,
        principal,
        checks: &checks,
        hooks: &loaded.hooks,
        hook_error: loaded.error.as_deref(),
        runtime: runtime.as_deref(),
        cipher: &cipher,
        models: models.as_ref(),
        deployments: deployments.as_ref(),
        general: &state.general,
        now: Utc::now(),
        changed_by: changed_by(auth.user_id.as_deref(), header),
        zones: &state.zones,
        alias_rule: state.server.config.sections.key_policy_fields.alias_rule(),
    };
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let no_effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &no_effects, auth);
    let call = ManagementCall {
        function_name: FUNCTION_NAME,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let handler = async move {
        run(&effects, data)
            .await
            .map_err(|proxy| ManagementFailure {
                exception: ExceptionFacts::default(),
                error: proxy_response(proxy),
            })
    };
    management_endpoint_wrapper::<Row, Response, _, NoEffects, NoEffects, NoEffects>(
        call, deps, handler,
    )
    .await
}

#[cfg_attr(test, mutants::skip)]
fn authenticate(context: Option<Extension<AuthContext>>) -> Option<(UserAPIKeyAuth, Principal)> {
    let principal = context?.0.principal;
    let auth = default_management_auth(principal.source_key.0.as_ref()).ok()?;
    Some((auth, principal))
}

// FastAPI decodes the required body before the route runs, so a body that is not the model is a 422.
#[cfg_attr(test, mutants::skip)]
fn request_from_body(body: &Bytes) -> Result<UpdateKeyRequest, Box<Response>> {
    let value = decode_key_request(body).map_err(|error| {
        Box::new(
            ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        )
    })?;
    UpdateKeyRequest::read(&value).map_err(|error| {
        Box::new(
            ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        )
    })
}

// The route's except: the ProxyException update_key_fn already raised is the response, logged once.
#[cfg_attr(test, mutants::skip)]
fn proxy_response(proxy: ProxyException) -> Response {
    tracing::error!("Error updating key: {}", proxy.message);
    denial_response(&proxy)
}
