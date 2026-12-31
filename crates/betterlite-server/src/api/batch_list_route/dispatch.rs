use super::BatchListRouteState;
use super::{credentials, response, transport};
use crate::api::batch_create_route::provider::batch_transport;
use crate::auth::auth_model_patterns::ModelPatternRule;
use crate::error_body::denial_response;
use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::BatchListRouteInput;
use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, authorize_model_for_key,
};
use betterlite_core::api::file_credentials::team::{TeamCredentialError, apply_team_credentials};
use betterlite_core::api::model_credentials::CredentialSource as _;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json as Field;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use futures_util::future::join_all;
use std::cell::Cell;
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
    let team = principal.and_then(|caller| team_id(caller.source_key.0.as_ref()?));
    let credentials = match authorized_model_credentials(
        state,
        principal,
        rule,
        max_recurse_depth,
        (model, &kind, team),
    )
    .await
    {
        Ok(credentials) => credentials,
        Err(response) => return *response,
    };
    match kind {
        ModelListKind::Target => list_target_deployments(state, input, model, team).await,
        ModelListKind::Model => list_model_page(state, input, model, credentials).await,
    }
}
async fn list_target_deployments(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    team: Option<&str>,
) -> Response {
    let server = &state.server;
    let Some(router) = server.shared.router.get() else {
        return response::no_router_failure();
    };
    let catalog = credentials::RouteCatalog { server };
    let rows = match registered_rows(&router, model) {
        Ok(rows) => rows,
        Err(failure) => return *failure,
    };
    let calls = rows.iter().filter_map(|row| {
        let data = catalog.target_fields(row, team)?;
        let provider = credentials::text_field(&data, "custom_llm_provider")
            .filter(|name| matches!(name.as_str(), "openai" | "vertex_ai"))?;
        let request = page_input(state, input, &provider, data);
        Some(run_provider_page(state, request))
    });
    // asyncio.gather: every row's request starts at once, and the pages that answered merge in catalog order
    let answered = join_all(calls).await.into_iter();
    let pages = answered.filter_map(Result::ok).collect();
    Json(BatchListRouteResult::merged(pages)).into_response()
}
// Listing rewrites the group for aliases and routing groups. Keep its registered name on the request's copies.
fn registered_rows(router: &ProxyRouter, model: &str) -> Result<Vec<Spec>, Box<Response>> {
    let (mut snapshot, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    if indexes.aliases.contains_key(model) || indexes.routing_groups.callable_group(model).is_some()
    {
        for row in &mut Arc::make_mut(&mut snapshot).models {
            row.extra
                .insert("model_name".to_owned(), Field::Text(row.model_name.clone()));
        }
    }
    // Infer only at the wildcard stage and capture the same registrations before the cost map can change.
    let (index, patterns) = (&snapshot.pattern_router, Cell::new(None));
    let lookup = CatalogLookup {
        inferred_provider: &|name| {
            let provider = (router.inferred)(name);
            patterns.set(index.get_pattern_rows(name, provider.as_deref()));
            provider
        },
        ..router.catalog_queries(&snapshot, &indexes).lookup
    };
    let mut rows = lookup.get_model_list(Some(model), None).map_err(|error| {
        let text = error.to_string();
        let failure = response::proxy_failure("internal_server_error", None, "500", &text);
        Box::new(failure)
    })?;
    for row in &mut rows {
        if let Some(Field::Text(group)) = row.extra.shift_remove("model_name") {
            row.model_name = group;
        }
    }
    let matched = patterns.into_inner().unwrap_or_default();
    for (row, (_, registered)) in rows.iter_mut().zip(matched) {
        if let Some(source) = registered {
            row.model_name = source.model_name;
        }
    }
    Ok(rows)
}
async fn list_model_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
    credentials: JsonObject,
) -> Response {
    let provider = credentials::text_field(&credentials, "custom_llm_provider")
        .unwrap_or_else(|| String::from("openai"));
    let request = page_input(state, input, &provider, credentials);
    let result = run_provider_page(state, request).await;
    page_response(result.map(|page| page.encode_for_model(model)))
}
async fn authorized_model_credentials(
    state: &BatchListRouteState,
    principal: Option<&Principal>,
    rule: Arc<ModelPatternRule>,
    max_recurse_depth: i64,
    (model, kind, team): (&str, &ModelListKind, Option<&str>),
) -> Result<JsonObject, Box<Response>> {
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
    let granted = authorize_model_for_key(Some(&catalog), &grants, model, caller).await;
    granted.map_err(|error| {
        let denied = AuthorizedCredentialsError::Unauthorized(error);
        Box::new(credentials::failure_response(denied, model))
    })?;
    if matches!(kind, ModelListKind::Target) {
        return Ok(JsonObject::new());
    }
    match catalog.credentials_with_provider(model, team) {
        Ok(Some(fields)) => Ok(fields),
        Ok(None) => Err(Box::new(response::model_failure(model))),
        Err(error) => Err(Box::new(denial_response(&error))),
    }
}
pub(super) async fn list_provider_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
    principal: Option<&Principal>,
) -> Response {
    let data = match provider_data(state, input, provider, principal) {
        Ok(data) => data,
        Err(error) => {
            let text = error.to_string();
            return response::proxy_failure("internal_server_error", None, "500", &text);
        }
    };
    let request = page_input(state, input, provider, data);
    page_response(run_provider_page(state, request).await)
}
fn page_input(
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
fn page_response(result: Result<BatchListRouteResult, transport::ProviderError>) -> Response {
    match result {
        Ok(page) => Json(page).into_response(),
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
