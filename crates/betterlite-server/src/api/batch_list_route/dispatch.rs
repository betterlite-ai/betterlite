use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_models::model_registration::JsonObject;

use super::BatchListRouteState;
use super::{credentials, response, transport};
use crate::auth::auth_model_patterns::ModelPatternRule;

pub(super) async fn list_target(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
) -> Response {
    let _credentials = match authorized_model_credentials(
        state,
        principal,
        rule,
        max_recurse_depth,
        model,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(response) => return response,
    };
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
    Json(BatchListRouteResult::merged(pages)).into_response()
}

pub(super) async fn list_model(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
) -> Response {
    let credentials = match authorized_model_credentials(
        state,
        principal,
        rule,
        max_recurse_depth,
        model,
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(response) => return response,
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

async fn authorized_model_credentials(
    state: &BatchListRouteState,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
    model: &str,
) -> Result<JsonObject, Response> {
    if state.server.executor.deployments.is_empty() {
        return Err(response::no_router_failure());
    }
    let Some(principal) = principal else {
        return Err(response::no_router_failure());
    };
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let grants = credentials::RouteModelGrant {
        rule,
        max_recurse_depth,
    };
    betterlite_core::api::file_credentials::routing::authorized_credentials(
        Some(&catalog),
        &grants,
        model,
        principal,
        "batch listing",
    )
    .await
    .map_err(|error| credentials::failure_response(error, model))
}

pub(super) async fn list_provider_page(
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
                StatusCode::INTERNAL_SERVER_ERROR,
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
