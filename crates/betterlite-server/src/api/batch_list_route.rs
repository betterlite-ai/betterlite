mod request;
mod response;
mod transport;

#[path = "batch_list_route/tests.rs"]
mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_config::sections::xai_identity::Settings as XaiSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::limit::validate_batch_list_limit;
use betterlite_core::api::batch_list_route::{
    BatchListHeaders, BatchListPlan, BatchListRouteInput, plan,
};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;

use crate::state::ServerState;

pub const BATCHES_PATH: &str = "/batches";
pub const V1_BATCHES_PATH: &str = "/v1/batches";
pub const PROVIDER_BATCHES_PATH: &str = "/{provider}/v1/batches";

pub(crate) struct BatchListRouteState {
    server: Arc<ServerState>,
    limits: ApiLimits,
    provider_settings: ResourceSdkSettings,
    xai_settings: XaiSettings,
}

impl BatchListRouteState {
    fn new(server: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::clone(server),
            limits: ApiLimits::default(),
            provider_settings: ResourceSdkSettings::from(
                server.config.sections.batch_provider_list.clone(),
            ),
            xai_settings: server.config.sections.xai_identity.clone(),
        }
    }
}

pub(crate) fn routes(server: &Arc<ServerState>) -> Router {
    let state = Arc::new(BatchListRouteState::new(server));
    Router::new()
        .route(BATCHES_PATH, get(list_default))
        .route(V1_BATCHES_PATH, get(list_default))
        .route(PROVIDER_BATCHES_PATH, get(list_provider))
        .with_state(state)
}

async fn list_default(State(state): State<Arc<BatchListRouteState>>, request: Request) -> Response {
    list(state, None, request).await
}

async fn list_provider(
    State(state): State<Arc<BatchListRouteState>>,
    Path(provider): Path<String>,
    request: Request,
) -> Response {
    list(state, Some(provider), request).await
}

async fn list(
    state: Arc<BatchListRouteState>,
    path_provider: Option<String>,
    request: Request,
) -> Response {
    let query = match request::query_params(request.uri().query()) {
        Ok(query) => query,
        Err(response) => return response,
    };
    if let Err(error) = validate_batch_list_limit(query.limit) {
        return response::limit_failure(&error);
    }
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let headers = request.headers().clone();
    let body = match request::request_body(&state, request).await {
        Ok(body) => body,
        Err(response) => return response,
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
    match plan(&input) {
        Err(error) => response::typed_input_failure(&error),
        Ok(BatchListPlan::Model { model }) => list_model(&state, &input, &model).await,
        Ok(BatchListPlan::Target {
            model,
            target_model_names: _,
        }) => list_model(&state, &input, &model).await,
        Ok(BatchListPlan::Provider { provider }) => {
            list_provider_page(&state, &input, &provider).await
        }
    }
}

async fn list_model(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
) -> Response {
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let Some(deployment) = state
        .server
        .executor
        .deployments
        .iter()
        .find(|deployment| deployment.model_group == model)
    else {
        return response::model_failure(model, response::ModelFailure::NotFound);
    };
    let provider = match &deployment.provider {
        betterlite_openai::chat::deployment::Provider::OpenAi { .. } => "openai",
        betterlite_openai::chat::deployment::Provider::Unsupported {
            model: provider_model,
        } => {
            return response::model_failure(provider_model, response::ModelFailure::Unsupported);
        }
    };
    let provider_input = transport::provider_input(
        provider,
        input,
        Some(deployment.api_base.clone()),
        deployment.api_key.clone(),
        deployment.organization.clone(),
    );
    match transport::list(
        &state.server.shared.client,
        &state.provider_settings,
        &state.xai_settings,
        provider_input,
    )
    .await
    {
        Ok(page) => Json(page.encode_for_model(model)).into_response(),
        Err(error) => transport::failure_response(error),
    }
}

async fn list_provider_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
) -> Response {
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let provider_input = transport::provider_input(provider, input, None, None, None);
    match transport::list(
        &state.server.shared.client,
        &state.provider_settings,
        &state.xai_settings,
        provider_input,
    )
    .await
    {
        Ok(page) => Json(page).into_response(),
        Err(error) => transport::failure_response(error),
    }
}
