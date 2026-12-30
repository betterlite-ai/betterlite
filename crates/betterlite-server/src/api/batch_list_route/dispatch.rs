use super::BatchListRouteState;
use super::{credentials, response, transport};
use crate::api::batch_create_route::provider::batch_transport;
use crate::auth::auth_model_patterns::ModelPatternRule;
use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::file_credentials::routing::authorized_credentials;
use betterlite_core::api::file_credentials::team::{TeamCredentialError, apply_team_credentials};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use std::sync::Arc;
pub(super) enum ModelListKind {
    Model,
    Target,
}

pub(super) struct ModelListRequest<'request> {
    pub(super) input: &'request BatchListRouteInput,
    pub(super) model: &'request str,
    pub(super) principal: Option<&'request Principal>,
    pub(super) rule: Arc<ModelPatternRule>,
    pub(super) max_recurse_depth: i64,
    pub(super) kind: ModelListKind,
}
pub(super) async fn list_model_or_target(
    state: &BatchListRouteState,
    request: ModelListRequest<'_>,
) -> Response {
    let ModelListRequest {
        input,
        model,
        principal,
        rule,
        max_recurse_depth,
        kind,
    } = request;
    let targets = match &kind {
        ModelListKind::Model => Vec::new(),
        ModelListKind::Target => match target_ids(state, model) {
            Ok(ids) => ids,
            Err(response) => return *response,
        },
    };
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
        Err(response) => return *response,
    };
    match kind {
        ModelListKind::Target => list_target_deployments(state, input, targets).await,
        ModelListKind::Model => list_model_page(state, input, model, credentials).await,
    }
}
// Router.alist_batches: get_model_list's rows for the first target group, each listed by its own ID; Err carries the reply to send now
fn target_ids(state: &BatchListRouteState, model: &str) -> Result<Vec<String>, Box<Response>> {
    let ids: Vec<String> = match state.server.shared.router.get() {
        Some(router) => {
            let (snapshot, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
            let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
            let rows = lookup.get_model_list(Some(model), None).map_err(|error| {
                let text = error.to_string();
                Box::new(response::proxy_failure(
                    "internal_server_error",
                    None,
                    "500",
                    &text,
                ))
            })?;
            rows.iter()
                .filter_map(|row| row.id().map(str::to_owned))
                .collect()
        }
        None => {
            let rows = state.server.executor.deployments.iter();
            let group = rows.filter(|deployment| deployment.model_group == model);
            group
                .map(|deployment| deployment.model_id.clone())
                .collect()
        }
    };
    if ids.is_empty() {
        return Err(Box::new(
            Json(BatchListRouteResult::merged(Vec::new())).into_response(),
        ));
    }
    Ok(ids)
}
async fn list_target_deployments(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    ids: Vec<String>,
) -> Response {
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let mut pages = Vec::with_capacity(ids.len());
    for id in ids {
        let Ok(Some(data)) = catalog.credentials_with_provider(&id, None) else {
            continue;
        };
        let provider = match credentials::text_field(&data, "custom_llm_provider").as_deref() {
            Some("openai") => "openai",
            Some("vertex_ai") => "vertex_ai",
            Some(_) | None => continue,
        };
        let provider_input = credential_input(state, input, provider, data);
        if let Ok(page) = run_provider_page(state, provider_input).await {
            pages.push(page);
        }
    }
    Json(BatchListRouteResult::merged(pages)).into_response()
}
fn credential_input(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
    data: JsonObject,
) -> transport::ProviderInput {
    let mut provider_input = transport::provider_input(
        provider,
        input,
        credentials::text_field(&data, "api_base"),
        credentials::text_field(&data, "api_key").map(secrecy::SecretString::from),
        credentials::text_field(&data, "organization"),
    );
    if provider == "vertex_ai" {
        provider_input.vertex = Some((batch_transport(&state.server, ApiLimits::default()), data));
    }
    provider_input
}
async fn list_model_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    credentials: JsonObject,
) -> Response {
    let provider = credentials::text_field(&credentials, "custom_llm_provider")
        .unwrap_or_else(|| String::from("openai"));
    list_credential_page(state, input, &provider, credentials, Some(model)).await
}
async fn authorized_model_credentials(
    state: &BatchListRouteState,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
    model: &str,
) -> Result<JsonObject, Box<Response>> {
    if state.server.executor.deployments.is_empty() {
        return Err(Box::new(response::no_router_failure()));
    }
    let Some(caller) = principal else {
        return Err(Box::new(response::no_router_failure()));
    };
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let grants = credentials::RouteModelGrant {
        rule,
        max_recurse_depth,
    };
    authorized_credentials(Some(&catalog), &grants, model, caller, "batch listing")
        .await
        .map_err(|error| Box::new(credentials::failure_response(error, model)))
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
    let data = match provider_data(state, input, provider, principal) {
        Ok(data) => data,
        Err(error) => {
            let text = error.to_string();
            return response::proxy_failure("internal_server_error", None, "500", &text);
        }
    };
    list_credential_page(state, input, provider, data, None).await
}
async fn list_credential_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
    data: JsonObject,
    model: Option<&str>,
) -> Response {
    let provider_input = credential_input(state, input, provider, data);
    match run_provider_page(state, provider_input).await {
        Ok(page) => match model {
            Some(model_name) => Json(page.encode_for_model(model_name)).into_response(),
            None => Json(page).into_response(),
        },
        Err(error) => transport::failure_response(&error),
    }
}
fn provider_data(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
    principal: Option<&Principal>,
) -> Result<JsonObject, ProviderDataError> {
    let mut data = input.data.clone();
    if let Some(caller) = principal {
        let catalog = credentials::RouteCatalog {
            server: &state.server,
        };
        let expansion = ExpansionContext {
            providers: &credentials::NoProviders,
            credentials: &CredentialSnapshot::default(),
            deployments: None,
        };
        apply_team_credentials(&mut data, Some(&catalog), caller, provider, &expansion)
            .map_err(|error| ProviderDataError::TeamCredentials(Box::new(error)))?;
    }
    Ok(data)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProviderDataError {
    #[error("team provider credential resolution failed")]
    TeamCredentials(#[source] Box<TeamCredentialError<ProxyException>>),
}
async fn run_provider_page(
    state: &BatchListRouteState,
    input: transport::ProviderInput,
) -> Result<BatchListRouteResult, transport::ProviderError> {
    transport::list(
        &state.server.shared.client,
        &state.provider_settings,
        &state.server.shared.live_secrets,
        &state.xai_settings,
        input,
    )
    .await
}
