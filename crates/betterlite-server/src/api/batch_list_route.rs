mod credentials;
mod dispatch;
mod managed;
mod request;
mod response;
mod transport;

#[path = "batch_list_route/tests.rs"]
mod tests;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::xai_identity::Settings as XaiSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::limit::validate_batch_list_limit;
use betterlite_core::api::batch_list_route::{
    BatchListHeaders, BatchListPlan, BatchListRouteInput, plan,
};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_model_patterns::ModelPatternRule;
use crate::state::ServerState;

pub const BATCHES_PATH: &str = "/batches";
pub const V1_BATCHES_PATH: &str = "/v1/batches";
pub const PROVIDER_BATCHES_PATH: &str = "/{provider}/v1/batches";

pub(crate) struct BatchListRouteState {
    server: Arc<ServerState>,
    managed_store: Option<Arc<betterlite_db::postgres_store::session::PostgresStore>>,
    limits: ApiLimits,
    provider_settings: ResourceSdkSettings,
    xai_settings: XaiSettings,
}

impl BatchListRouteState {
    pub(crate) fn new(server: &Arc<ServerState>) -> Self {
        Self {
            server: Arc::clone(server),
            managed_store: server
                .managed_batch_store
                .get_or_init(|| crate::app::spend::cli_writer_store(server))
                .clone(),
            limits: ApiLimits::default(),
            provider_settings: ResourceSdkSettings::from(
                server.config.sections.batch_provider_list.clone(),
            ),
            xai_settings: server.config.sections.xai_identity.clone(),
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
        Err(response) => return response,
    };
    if let Err(error) = validate_batch_list_limit(query.limit) {
        return response::limit_failure(&error);
    }
    let after = query.after.as_deref().unwrap_or("None");
    let limit = query
        .limit
        .map_or_else(|| String::from("None"), |value| value.to_string());
    tracing::debug!("GET /v1/batches after={after} limit={limit}");
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let headers = request.headers().clone();
    let caller = request.extensions().get::<AuthContext>().cloned();
    let model_rule = request
        .extensions()
        .get::<Arc<ModelPatternRule>>()
        .cloned()
        .unwrap_or_else(|| Arc::new(ModelPatternRule::default()));
    let max_recurse_depth =
        crate::auth::auth_model_patterns::max_recurse_depth_for_request(&request);
    let principal = caller.as_ref().map(|context| context.principal.clone());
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
    if managed::listing_enabled(&state) {
        tracing::debug!("Using managed objects table for batch listing");
        match managed::list(&state, &input, principal.as_ref()).await {
            Ok(Some(page)) => return Json(page).into_response(),
            Ok(None) => {}
            Err(error) => return managed::failure_response(error),
        }
    }
    match plan(&input) {
        Err(error) => response::typed_input_failure(&error),
        Ok(BatchListPlan::Model { model }) => {
            dispatch::list_model_or_target(
                &state,
                &input,
                &model,
                principal.as_ref(),
                model_rule,
                max_recurse_depth,
                dispatch::ModelListKind::Model,
            )
            .await
        }
        Ok(BatchListPlan::Target { model, .. }) => {
            dispatch::list_model_or_target(
                &state,
                &input,
                &model,
                principal.as_ref(),
                model_rule,
                max_recurse_depth,
                dispatch::ModelListKind::Target,
            )
            .await
        }
        Ok(BatchListPlan::Provider { provider }) => {
            dispatch::list_provider_page(&state, &input, &provider, principal.as_ref()).await
        }
    }
}
