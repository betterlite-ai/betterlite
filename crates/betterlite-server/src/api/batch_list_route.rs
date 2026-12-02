mod credentials;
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
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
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
    match managed::list(&state, &input, principal.as_ref()).await {
        Ok(Some(page)) => return Json(page).into_response(),
        Ok(None) => {}
        Err(error) => return managed::failure_response(error),
    }
    match plan(&input) {
        Err(error) => response::typed_input_failure(&error),
        Ok(BatchListPlan::Model { model }) => {
            list_model(
                &state,
                &input,
                &model,
                principal.as_ref(),
                model_rule,
                max_recurse_depth,
            )
            .await
        }
        Ok(BatchListPlan::Target { model, .. }) => {
            list_target(
                &state,
                &input,
                &model,
                principal.as_ref(),
                model_rule,
                max_recurse_depth,
            )
            .await
        }
        Ok(BatchListPlan::Provider { provider }) => {
            list_provider_page(&state, &input, &provider, principal.as_ref()).await
        }
    }
}

async fn list_target(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
) -> Response {
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let Some(principal) = principal else {
        return response::no_router_failure();
    };
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let grants = credentials::RouteModelGrant {
        rule,
        max_recurse_depth,
    };
    if let Err(error) = betterlite_core::api::file_credentials::routing::authorized_credentials(
        Some(&catalog),
        &grants,
        model,
        principal,
        "batch listing",
    )
    .await
    {
        return credentials::failure_response(error, model);
    }
    let deployments: Vec<_> = state
        .server
        .executor
        .deployments
        .iter()
        .filter(|deployment| deployment.model_group == model)
        .collect();
    if deployments.is_empty() {
        return response::model_failure(model, response::ModelFailure::NotFound);
    }
    let mut pages = Vec::with_capacity(deployments.len());
    for deployment in deployments {
        let provider = match &deployment.provider {
            betterlite_openai::chat::deployment::Provider::OpenAi { .. } => "openai",
            betterlite_openai::chat::deployment::Provider::Unsupported { model } => {
                return response::model_failure(model, response::ModelFailure::Unsupported);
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
            Ok(page) => pages.push(page),
            Err(error) => return transport::failure_response(error),
        }
    }
    Json(betterlite_core::api::batch_list_route::page::BatchListRouteResult::merged(pages))
        .into_response()
}

async fn list_model(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
) -> Response {
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let Some(principal) = principal else {
        return response::no_router_failure();
    };
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let grants = credentials::RouteModelGrant {
        rule,
        max_recurse_depth,
    };
    let credentials = match betterlite_core::api::file_credentials::routing::authorized_credentials(
        Some(&catalog),
        &grants,
        model,
        principal,
        "batch listing",
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(error) => return credentials::failure_response(error, model),
    };
    let provider = credentials::text_field(&credentials, "custom_llm_provider")
        .unwrap_or_else(|| String::from("openai"));
    let provider_input = transport::provider_input(
        &provider,
        input,
        credentials::text_field(&credentials, "api_base"),
        credentials::text_field(&credentials, "api_key").map(secrecy::SecretString::from),
        credentials::text_field(&credentials, "organization"),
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
    principal: Option<&Principal>,
) -> Response {
    if state.server.executor.deployments.is_empty() {
        return response::no_router_failure();
    }
    let mut data = input.data.clone();
    if let Some(principal) = principal {
        let catalog = credentials::RouteCatalog {
            server: &state.server,
        };
        let expansion = ExpansionContext {
            providers: &credentials::NoProviders,
            credentials: &CredentialSnapshot::default(),
            deployments: None,
        };
        if let Err(error) = betterlite_core::api::file_credentials::team::apply_team_credentials(
            &mut data,
            Some(&catalog),
            principal,
            provider,
            &expansion,
        ) {
            return response::proxy_failure(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal_server_error",
                None,
                "500",
                &error.to_string(),
            );
        }
    }
    let provider_input = transport::provider_input(
        provider,
        input,
        credentials::text_field(&data, "api_base"),
        credentials::text_field(&data, "api_key").map(secrecy::SecretString::from),
        credentials::text_field(&data, "organization"),
    );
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
