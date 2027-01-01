pub(super) mod credentials;
mod dispatch;
mod managed;
pub(super) mod request;
mod response;
pub(crate) mod transport;

mod tests;
use crate::api::batch_create_route::provider::batch_transport;
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_model_patterns::{ModelPatternRule, max_recurse_depth_for_request};
use crate::state::ServerState;
use axum::Json;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::xai_identity::Settings as XaiSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::limit::validate_batch_list_limit;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::batch_list_route::{
    BatchListHeaders, BatchListPlan, BatchListQuery, BatchListRouteError, BatchListRouteInput, plan,
};
use betterlite_core::api::batch_provider_list::{
    BatchListProvider, BatchProviderList, BatchProviderListInput,
};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use std::sync::{Arc, PoisonError};
pub const BATCHES_PATH: &str = "/batches";
pub const V1_BATCHES_PATH: &str = "/v1/batches";
pub const PROVIDER_BATCHES_PATH: &str = "/{provider}/v1/batches";

pub(crate) struct BatchListRouteState {
    server: Arc<ServerState>,
    managed_store: Option<Arc<PostgresStore>>,
    limits: ApiLimits,
    provider_settings: ResourceSdkSettings,
    xai_settings: XaiSettings,
    secrets: LiveSecrets,
}

impl BatchListRouteState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::clone(server),
            managed_store: server
                .managed_batch_store
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| cli_writer_store(server))
                .clone(),
            limits: ApiLimits::default(),
            provider_settings: ResourceSdkSettings::from(
                server.config.sections.batch_provider_list.clone(),
            ),
            xai_settings: server.config.sections.xai_identity.clone(),
            secrets: server.shared.live_secrets.clone(),
        }
    }
}
pub(crate) async fn list(
    State(state): State<Arc<BatchListRouteState>>,
    request: Request,
) -> Response {
    let path_provider = request
        .uri()
        .path()
        .strip_suffix("/v1/batches")
        .and_then(|provider| provider.strip_prefix('/'))
        .filter(|provider| !provider.is_empty())
        .map(str::to_owned);
    let query = match request::query_params(request.uri().query()) {
        Ok(query) => query,
        Err(response) => return *response,
    };
    if let Err(error) = validate_batch_list_limit(query.limit) {
        return response::limit_failure(&error);
    }
    let after = query.after.as_deref().unwrap_or("None");
    let limit = query
        .limit
        .map_or_else(|| String::from("None"), |value| value.to_string());
    tracing::debug!("GET /v1/batches after={after} limit={limit}");
    if state.server.shared.router.get().is_none() {
        return response::no_router_failure();
    }
    Box::pin(prepare_authenticated_request(
        state,
        request,
        path_provider,
        query,
    ))
    .await
}
async fn prepare_authenticated_request(
    state: Arc<BatchListRouteState>,
    request: Request,
    path_provider: Option<String>,
    query: BatchListQuery,
) -> Response {
    let headers = request.headers().clone();
    let caller = request.extensions().get::<AuthContext>().cloned();
    let model_rule = request
        .extensions()
        .get::<Arc<ModelPatternRule>>()
        .cloned()
        .unwrap_or_else(|| Arc::new(ModelPatternRule::default()));
    let max_recurse_depth = max_recurse_depth_for_request(&request);
    let body = match request::request_body(&state.limits, request.into_body()).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let input = BatchListRouteInput {
        data: body,
        query,
        headers: BatchListHeaders {
            x_litellm_model: request::header_text(&headers, "x-litellm-model"),
            custom_llm_provider: request::header_text(&headers, "custom-llm-provider"),
        },
        provider: path_provider,
    };
    Box::pin(dispatch_input(
        state,
        input,
        caller,
        model_rule,
        max_recurse_depth,
    ))
    .await
}
async fn dispatch_input(
    state: Arc<BatchListRouteState>,
    input: BatchListRouteInput,
    principal: Option<AuthContext>,
    model_rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
) -> Response {
    let caller = principal.as_ref().map(|context| &context.principal);
    if managed::listing_enabled(&state) {
        tracing::debug!("Using managed objects table for batch listing");
        match managed::list(&state, &input, caller).await {
            Ok(Some(page)) => return Json(page).into_response(),
            Ok(None) => {}
            Err(error) => {
                return response::proxy_failure(
                    "internal_server_error",
                    None,
                    "500",
                    &error.to_string(),
                );
            }
        }
    }
    let route_plan = plan(&input);
    dispatch_plan(
        state,
        input,
        (caller, model_rule, max_recurse_depth),
        route_plan,
    )
    .await
}
async fn dispatch_plan(
    state: Arc<BatchListRouteState>,
    input: BatchListRouteInput,
    authorization: (Option<&Principal>, Arc<ModelPatternRule>, i64),
    route_plan: Result<BatchListPlan, BatchListRouteError>,
) -> Response {
    let (principal, model_rule, max_recurse_depth) = authorization;
    let plan = match route_plan {
        Ok(plan) => plan,
        Err(error) => return response::typed_input_failure(&error),
    };
    let (model, kind) = match plan {
        BatchListPlan::Model { model } => (model, dispatch::ModelListKind::Model),
        BatchListPlan::Target { model, .. } => (model, dispatch::ModelListKind::Target),
        BatchListPlan::Provider { provider } => {
            return dispatch::list_provider_page(&state, &input, &provider, principal).await;
        }
    };
    dispatch::list_model_or_target(
        &state,
        dispatch::ModelListRequest {
            input: &input,
            model: &model,
            principal,
            rule: model_rule,
            max_recurse_depth,
            kind,
        },
    )
    .await
}

pub(crate) async fn list_provider(
    server: &ServerState,
    request: BatchProviderListInput,
) -> Result<BatchListRouteResult, transport::ProviderError> {
    let sections = &server.config.sections;
    let resolved = BatchProviderList {
        settings: ResourceSdkSettings::from(sections.batch_provider_list.clone()),
        secrets: server.shared.live_secrets.clone(),
    };
    let vertex = matches!(request.provider, BatchListProvider::VertexAi)
        .then(|| batch_transport(server, ApiLimits::default()));
    transport::dispatch(
        &server.shared.client,
        &sections.xai_identity,
        &resolved,
        &request,
        vertex,
    )
    .await
}
