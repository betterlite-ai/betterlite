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
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, authorize_model_for_key, authorized_credentials,
};
use betterlite_core::api::file_credentials::team::{TeamCredentialError, apply_team_credentials};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json as Field;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use futures_util::future::join_all;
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
    let grants = credentials::RouteModelGrant {
        rule,
        max_recurse_depth,
    };
    let credentials =
        match authorized_model_credentials(state, principal, grants, model, &kind).await {
            Ok(credentials) => credentials,
            Err(response) => return *response,
        };
    match kind {
        ModelListKind::Target => list_target_deployments(state, input, model).await,
        ModelListKind::Model => list_model_page(state, input, model, credentials).await,
    }
}
// Router.alist_batches: every get_model_list row of the target group, each request started at once
async fn list_target_deployments(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    model: &str,
) -> Response {
    let found = match target_rows(state, model) {
        Ok(found) => found,
        Err(failure) => return *failure,
    };
    let calls = found.into_iter().filter_map(|data| {
        let provider = match credentials::text_field(&data, "custom_llm_provider").as_deref() {
            Some("openai") => "openai",
            Some("vertex_ai") => "vertex_ai",
            Some(_) | None => return None,
        };
        let request = page_input(state, input, provider, data);
        Some(run_provider_page(state, request))
    });
    // asyncio.gather: every row's request starts at once, and the pages that answered merge in catalog order
    let answered = join_all(calls).await.into_iter();
    let pages = answered.filter_map(Result::ok).collect();
    Json(BatchListRouteResult::merged(pages)).into_response()
}
// the target rows from one live snapshot, resolved before any request leaves
fn target_rows(state: &BatchListRouteState, model: &str) -> Result<Vec<JsonObject>, Box<Response>> {
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    let Some(router) = state.server.shared.router.get() else {
        return Err(Box::new(response::no_router_failure()));
    };
    Ok(registered_rows(&router, model)?
        .iter()
        .filter_map(|row| catalog.target_fields(row).ok().flatten())
        .collect())
}

// Listing rewrites the group for aliases and routing groups. Keep its registered name on the request's copies.
fn registered_rows(
    router: &ProxyRouter,
    model: &str,
) -> Result<Vec<DeploymentSpec>, Box<Response>> {
    let (mut snapshot, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    if indexes.aliases.contains_key(model) || indexes.routing_groups.callable_group(model).is_some()
    {
        for row in &mut Arc::make_mut(&mut snapshot).models {
            row.extra
                .insert("model_name".to_owned(), Field::Text(row.model_name.clone()));
        }
    }
    let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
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
    // Wildcard copies come from PatternCatalog, which holds the original registration beside each substitution.
    if rows
        .first()
        .is_some_and(|row| !snapshot.name_index.contains_key(&row.model_name))
    {
        let provider = (lookup.inferred_provider)(model);
        let patterns = snapshot
            .pattern_router
            .get_pattern_rows(model, provider.as_deref());
        for (row, (_, registered)) in rows.iter_mut().zip(patterns.unwrap_or_default()) {
            if let Some(source) = registered {
                row.model_name = source.model_name;
            }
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
    list_credential_page(state, input, &provider, credentials, Some(model)).await
}
async fn authorized_model_credentials(
    state: &BatchListRouteState,
    principal: Option<&Principal>,
    grants: credentials::RouteModelGrant,
    model: &str,
    kind: &ModelListKind,
) -> Result<JsonObject, Box<Response>> {
    let Some(caller) = principal else {
        return Err(Box::new(response::no_router_failure()));
    };
    let catalog = credentials::RouteCatalog {
        server: &state.server,
    };
    // the target group's name is granted on its own, so a blocked or missing first row never decides the listing
    if matches!(kind, ModelListKind::Target) {
        let granted = authorize_model_for_key(Some(&catalog), &grants, model, caller).await;
        return granted.map(|()| JsonObject::new()).map_err(|error| {
            let denied = AuthorizedCredentialsError::Unauthorized(error);
            Box::new(credentials::failure_response(denied, model))
        });
    }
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
    let data = match provider_data(state, input, provider, principal) {
        Ok(data) => data,
        Err(error) => {
            let text = error.to_string();
            return response::proxy_failure("internal_server_error", None, "500", &text);
        }
    };
    list_credential_page(state, input, provider, data, None).await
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
async fn list_credential_page(
    state: &BatchListRouteState,
    input: &BatchListRouteInput,
    provider: &str,
    data: JsonObject,
    model: Option<&str>,
) -> Response {
    let provider_input = page_input(state, input, provider, data);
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
