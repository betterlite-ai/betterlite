use crate::api::llm_api_exception::{self as api, convert::Raised};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::routing::{router_weights::Scope, routing_budgets::period_inputs};
use crate::state::ServerState;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError as Blocked;
use betterlite_models::deployment_filters::get_order_filtered_deployments;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
use betterlite_router::cooldown_state::filter::all_blocked;
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_catalog::types::{
    Authority, Candidates, CatalogMatch, LookupRequest,
};
use betterlite_router::deployment_credentials::selection::{
    deployment_usable_by_team, is_deployment_blocked,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::router_core::candidates::{weights, without_blocked};
use betterlite_router::simple_shuffle::scoped::select;
use std::sync::{Arc, PoisonError};

use axum::response::Response;
use betterlite_core::operation::embedding::EmbeddingRoute;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::provider_error::ProviderFailure;

use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights;

use super::stepped::bind_model;
use super::vertex::{Selected, Settings, resolve, startup_settings};
use super::{Dispatch, Hooked, NoRules, TracingCallLog, internal_message};
use super::{EmbeddingState, render};

pub(super) struct NotFound {
    pub(super) message: String,
}

pub(super) async fn route(
    state: &EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    target: Option<Selection>,
) -> Result<Pick, NotFound> {
    let model_text = model.map(str::to_owned);
    let scope = router_weights::scope(caller, model).await;
    let executor = Arc::clone(&state.executor);
    // the AsyncFn bound cannot prove Send for a captured reference, so the attempt owns its reads
    let attempt = move || {
        let shared_executor = Arc::clone(&executor);
        let shared_model = model_text.clone();
        let scoped = Arc::clone(&scope);
        let current = target.clone();
        async move {
            let text = shared_model.as_deref().unwrap_or("None");
            let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
            if let Some(input) = current {
                return admitted(input, shared_model.as_deref().unwrap_or_default(), &scoped)
                    .ok_or_else(|| ProxyModelNotFoundError::new(endpoint, text, true));
            }
            let deployment = scoped
                .pick(&shared_executor)
                .map_err(|_error| ProxyModelNotFoundError::new(endpoint, text, true))?;
            Ok(Ok((deployment.clone(), None)))
        }
    };
    let read_through = state.read_through.as_deref();
    match route_with_read_through(model, read_through, attempt).await {
        Ok(deployment) => Ok(deployment),
        Err(error) => Err(NotFound {
            message: state
                .executor
                .redactor
                .redact_internal_details(&error.detail.error),
        }),
    }
}

pub(super) fn not_found_response(not_found: NotFound, call_id: &str) -> Response {
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: not_found.message.clone(),
        upstream_headers: None,
    };
    render(route, call_id, None, Some(not_found.message))
}

pub(super) async fn selected(
    state: &mut EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    step @ (server, hook): Step<'_>,
    id: &str,
) -> Result<ChatDeployment, Response> {
    let auth = &hook.hooks.key;
    let key = GrantToken::of(auth);
    let grants = access::KeyGrants {
        models: key.models,
        team_models: key.team_models,
    };
    let saved = hook.data.get("_router_weights").cloned();
    let principal = (key.team_id, auth_is_proxy_admin(auth), grants);
    let target = (Arc::clone(server), principal, saved);
    match route(state, model, caller, Some(target)).await {
        Ok(Ok((row, Some(mut settings)))) => {
            let value = hook.data.get("mock_response").cloned().unwrap_or_default();
            let Ok(client) = serde_json::from_value::<Option<_>>(value) else {
                let (status, message) = (Some(400), "Invalid mock_response".to_owned());
                return Err(refusal(state, step, Raised { status, message }, id).await);
            };
            settings.mock = client.or(settings.mock);
            let log = Arc::new(TracingCallLog);
            state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
            state.calls = Arc::new(Selected(state.clone(), Arc::clone(server), settings));
            Ok(row)
        }
        Ok(Ok((row, None))) => Ok(row),
        Ok(Err(raised)) => Err(refusal(state, step, raised, id).await),
        Err(missing) => Err(not_found_response(missing, id)),
    }
}
type Step<'call> = (&'call Arc<ServerState>, &'call Hooked);
async fn refusal(state: &EmbeddingState, step: Step<'_>, cause: Raised, id: &str) -> Response {
    let (server, hook) = step;
    let (redactor, sections) = (&state.executor.redactor, &server.config.sections);
    let exit = match route_exit(&state.failure, server).await {
        Ok(exit) => exit,
        Err(error) => return internal_message(&error.to_string(), id, None, redactor),
    };
    let call = api::FailureCall {
        key: &hook.hooks.key,
        data: hook.data.clone(),
        call_id: Some(id),
        model_id: None,
        version: Some(env!("CARGO_PKG_VERSION")),
        redactor,
        notices: &server.proxy_diagnostics.notices,
        timing: sections.detailed_timing,
        logging: Some(exit.logging(&hook.logging)),
    };
    let error = api::LlmApiFailure::from(cause);
    let handler = api::handle_llm_api_exception(error, call, &exit.proxy_logging);
    let reply = Box::pin(handler).await;
    reply.response(sections.error_body_call_id.include_call_id_in_error_body)
}
type Pick = Result<(ChatDeployment, Option<Settings>), Raised>;
type Principal = (Option<String>, bool, access::KeyGrants);
type Selection = (Arc<ServerState>, Principal, Option<JsonValue>);
fn admitted(target: Selection, requested: &str, scope: &Scope) -> Option<Pick> {
    let (server, (owner, proxy_admin, grants), saved) = target;
    let Some(router) = server.shared.router.get() else {
        let row = scope.pick(&server.executor).ok()?;
        return Some(Ok((row.clone(), startup_settings(&server, row))));
    };
    let authority = Authority {
        team_id: owner.as_deref().filter(|team| !team.is_empty()),
        proxy_admin,
    };
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let lookup = LookupRequest {
        model: requested,
        specific_deployment: false,
        authority,
    };
    let query = router.catalog_queries(&view, &indexes);
    let resolved = router.resolve_candidates(&view, &indexes, &lookup);
    if let Ok(found) = &resolved
        && let Candidates::Single(row) = &found.candidates
        && !proxy_admin
        && !deployment_usable_by_team(row, authority.team_id)
    {
        return None;
    }
    let (group, rows) = match candidate_pool(&query, lookup, resolved) {
        Ok(pair) => pair,
        Err(error) => return Some(Err(error)),
    };
    let request = access::AccessFilterRequest {
        model: &group,
        deployments: &rows,
        metadata: Some(&grants),
        litellm_metadata: None,
        team_id: authority.team_id,
    };
    let scoped = saved.as_ref().and_then(|all| all.get(&group));
    installed(&server, scoped, (&request, &query))
}
fn candidate_pool(
    query: &Queries<'_>,
    lookup: LookupRequest<'_>,
    resolved: Result<CatalogMatch, LookupError>,
) -> Result<(String, Vec<Spec>), Raised> {
    let model = lookup.model;
    let failure = |status, message| Raised {
        status: Some(status),
        message,
    };
    let team = lookup.authority.team_id;
    let listed = query.lookup.get_model_list(Some(model), team);
    if listed.is_ok_and(|rows| all_blocked(&rows)) {
        let blocked = Blocked {
            model: model.to_owned(),
        };
        return Err(failure(Blocked::STATUS.as_u16(), blocked.to_string()));
    }
    let bad_request = |error: LookupError| failure(400, error.to_string());
    let found = match resolved {
        Ok(found) => found,
        Err(LookupError::NoHealthyDeployments { model: name }) => return Ok((name, Vec::new())),
        Err(error) => return Err(bad_request(error)),
    };
    match found.candidates {
        Candidates::Single(row) if is_deployment_blocked(&row) => {
            let backend = found.group;
            let message =
                format!("Model '{backend}' is currently paused and cannot accept requests.");
            Err(failure(503, message))
        }
        Candidates::Single(row) => Ok((model.to_owned(), vec![*row])),
        Candidates::Pool(pool) => {
            let rows =
                filter_team_based_models(pool, lookup.authority, model).map_err(bad_request)?;
            Ok((found.group, rows))
        }
    }
}
type Pool<'row> = (&'row access::AccessFilterRequest<'row>, &'row Queries<'row>);
fn installed(server: &ServerState, saved: Option<&JsonValue>, pool: Pool<'_>) -> Option<Pick> {
    let ((request, query), chat) = (pool, &server.executor);
    let refused = |status, message| Some(Err(Raised { status, message }));
    let allowed =
        access::filter_by_access_groups(request, query.access_groups, &query.lookup).ok()?;
    let (now, zones) = period_inputs(server);
    let open = match reserved_deployments(request.model, &allowed, request.team_id, now, &zones) {
        Ok(available) => get_order_filtered_deployments(without_blocked(available), None),
        Err(error) => {
            let message = chat.redactor.redact_internal_details(&error.to_string());
            return refused(Some(400), message);
        }
    };
    let ids = open.iter().map(|row| row.id().unwrap_or_default());
    let weighted: Vec<_> = ids.zip(weights(&open).ok()?).collect();
    let scoped = saved.and_then(|value| serde_json::from_value(value.clone()).ok());
    let mut random = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    let index = select(&weighted, &scoped.unwrap_or_default(), &mut *random).ok()?;
    drop(random);
    let selected = open.get(index)?;
    let configured = template(query, selected)?;
    match resolve(server, configured) {
        Ok((mut row, settings)) => {
            if litellm_model(selected) != litellm_model(configured) {
                bind_model(server, &mut row, litellm_model(selected))?;
            }
            Some(Ok((row, Some(settings))))
        }
        Err(error) => {
            tracing::warn!(cause = %chat.redactor.redact_internal_details(&error.to_string()));
            let message = "the embedding deployment could not be decoded".to_owned();
            refused(Some(500), message)
        }
    }
}

// Pattern lookup replaces the model in a copy. Resolve the provider and credentials from its original row.
fn template<'a>(query: &'a Queries<'_>, selected: &'a Spec) -> Option<&'a Spec> {
    let public = text(&selected.model_info, "team_public_model_name");
    if !selected.model_name.contains('*') && !public.is_some_and(|name| name.contains('*')) {
        return Some(selected);
    }
    let catalog = query.lookup.catalog;
    let indices = catalog.name_index.get(&selected.model_name)?;
    let mut matching = indices
        .iter()
        .filter_map(|index| catalog.models.get(*index))
        .filter(|row| {
            row.model_info == selected.model_info
                && row.litellm_params.len() == selected.litellm_params.len()
                && row.litellm_params.iter().all(|(key, value)| {
                    key == "model" || selected.litellm_params.get(key) == Some(value)
                })
        });
    let original = matching.next()?;
    matching.all(|row| row == original).then_some(original)
}
