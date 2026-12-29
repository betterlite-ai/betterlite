use super::vertex::{Selected, Settings, resolve, startup_settings};
use super::{Dispatch, EmbeddingState, Hooked, NoRules, TracingCallLog, internal_message, render};
use crate::api::llm_api_exception::{self as api, PlainFailure, convert::Raised};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights::{self, Scope};
use crate::routing::routing_budgets::period_inputs;
use crate::state::ServerState;
use axum::response::Response;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError as Blocked;
use betterlite_core::operation::embedding::EmbeddingRoute;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_models::decisions::Json;
use betterlite_models::deployment_filters::get_order_filtered_deployments;
use betterlite_openai::chat::provider_error::ProviderFailure;
use betterlite_openai::chat::{deployment::ChatDeployment, execution::ChatExecutor};
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
use betterlite_router::cooldown_state::filter::all_blocked;
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::types::{
    Authority, Candidates, CatalogMatch as Found, LookupRequest,
};
use betterlite_router::deployment_credentials::selection as credentials;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::router_core::candidates::{weights, without_blocked};
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::simple_shuffle::scoped::select;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use std::sync::{Arc, PoisonError};

pub(super) struct NotFound(String);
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
        let (chat, scoped) = (Arc::clone(&executor), Arc::clone(&scope));
        let (requested, current) = (model_text.clone(), target.clone());
        async move {
            let name = requested.as_deref();
            let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
            let picked = match current {
                Some(input) => admitted(input, name.unwrap_or_default(), &scoped).await,
                None => scoped.pick(&chat).ok().map(|row| Ok((row.clone(), None))),
            };
            picked
                .ok_or_else(|| ProxyModelNotFoundError::new(endpoint, name.unwrap_or("None"), true))
        }
    };
    let redactor = &state.executor.redactor;
    route_with_read_through(model, state.read_through.as_deref(), attempt)
        .await
        .map_err(|error| NotFound(redactor.redact_internal_details(&error.detail.error)))
}
pub(super) fn not_found_response(NotFound(message): NotFound, call_id: &str) -> Response {
    let route = EmbeddingRoute {
        failure: ProviderFailure {
            status: ProxyModelNotFoundError::STATUS.as_u16(),
            error_type: String::from("invalid_request_error"),
            param: None,
        },
        message: message.clone(),
        upstream_headers: None,
    };
    render(route, call_id, None, Some(message))
}
pub(super) async fn selected(
    state: &mut EmbeddingState,
    model: Option<&str>,
    caller: &IntakeCaller,
    step @ (server, hook): Step<'_>,
    id: &str,
) -> Result<ChatDeployment, Box<Response>> {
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
                let error = rejected(400, "Invalid mock_response".to_owned());
                let reply = refusal(state, step, error, id).await;
                return Err(Box::new(reply));
            };
            settings.mock = client.or(settings.mock);
            let log = Arc::new(TracingCallLog);
            state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
            state.calls = Arc::new(Selected(state.clone(), Arc::clone(server), settings));
            Ok(row)
        }
        Ok(Ok((row, None))) => Ok(row),
        Ok(Err(raised)) => Err(Box::new(refusal(state, step, raised, id).await)),
        Err(missing) => Err(Box::new(not_found_response(missing, id))),
    }
}
type Rejection = Box<PlainFailure>;
fn rejected(code: u16, message: String) -> Rejection {
    let status = Some(code);
    Box::new(PlainFailure::from(Raised { status, message }))
}
type Step<'call> = (&'call Arc<ServerState>, &'call Hooked);
async fn refusal(state: &EmbeddingState, step: Step<'_>, cause: Rejection, id: &str) -> Response {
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
    let error = api::LlmApiFailure::Other(cause);
    let handler = api::handle_llm_api_exception(error, call, &exit.proxy_logging);
    let reply = Box::pin(handler).await;
    reply.response(sections.error_body_call_id.include_call_id_in_error_body)
}
type Pick = Result<(ChatDeployment, Option<Settings>), Rejection>;
type Principal = (Option<String>, bool, access::KeyGrants);
type Selection = (Arc<ServerState>, Principal, Option<JsonValue>);
async fn admitted(target: Selection, requested: &str, scope: &Scope) -> Option<Pick> {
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
    let query = || router.catalog_queries(&view, &indexes);
    let mut resolved = router.resolve_candidates(&view, &indexes, &lookup);
    if let Ok(found) = &mut resolved
        && !retain_eligible(found, authority)
    {
        return None;
    }
    let found = match screened(&query(), lookup, resolved) {
        Ok(eligible) => eligible?,
        Err(error) => return Some(Err(error)),
    };
    let request = access::AccessFilterRequest {
        model: match &found.candidates {
            Candidates::Single(_) => requested,
            Candidates::Pool(_) => &found.group,
        },
        deployments: found.candidates.deployments(),
        metadata: Some(&grants),
        litellm_metadata: None,
        team_id: authority.team_id,
    };
    let allowed =
        access::filter_by_access_groups(&request, query().access_groups, &query().lookup).ok()?;
    installed(&server, saved.as_ref(), (&found, &allowed, lookup, &query)).await
}
fn retain_eligible(found: &mut Found, authority: Authority<'_>) -> bool {
    match &mut found.candidates {
        Candidates::Single(row) => {
            authority.proxy_admin || credentials::deployment_usable_by_team(row, authority.team_id)
        }
        // Pattern lookup substitutes request text into the provider model before dispatch.
        Candidates::Pool(rows) => {
            let group = found.group.as_str();
            rows.retain(|row| {
                let public = text(&row.model_info, "team_public_model_name");
                row.model_name == group
                    || (!row.model_name.contains('*')
                        && public.is_none_or(|name| name == group || !name.contains('*')))
            });
            !rows.is_empty()
        }
    }
}
fn screened(
    query: &Queries<'_>,
    lookup: LookupRequest<'_>,
    resolved: Result<Found, LookupError>,
) -> Result<Option<Found>, Rejection> {
    let (model, team) = (lookup.model, lookup.authority.team_id);
    let listed = query.lookup.get_model_list(Some(model), team);
    if listed.is_ok_and(|rows| all_blocked(&rows)) {
        let name = model.to_owned();
        let blocked = Blocked { model: name };
        return Err(rejected(Blocked::STATUS.as_u16(), blocked.to_string()));
    }
    match resolved {
        Ok(found) => Ok(Some(found)),
        Err(LookupError::NoHealthyDeployments { .. }) => Ok(None),
        Err(error) => Err(rejected(400, error.to_string())),
    }
}
type Catalog<'row> = &'row (dyn Fn() -> Queries<'row> + Sync);
async fn exhausted(server: &ServerState, group: &str, query: Catalog<'_>) -> Rejection {
    let sections = &server.config.sections;
    let ids = |name| {
        let mut result = Vec::new();
        for value in query().lookup.get_model_ids(name, false) {
            if let Json::Text(id) = value {
                result.push(id);
            }
        }
        result
    };
    let named = ids(Some(group));
    let (cooldown, cooling) = if let Some(runtime) = &server.token_limits {
        let reads = CooldownReads {
            service: Arc::clone(&runtime.cooldowns),
        };
        let active = reads.cooling(&ids(None)).await;
        (reads.min_cooldown(&named), active)
    } else {
        (sections.cooldown_decisions.cooldown_time, Vec::new())
    };
    let checks = sections.static_eligibility.enable_pre_call_checks;
    let error = NoDeployment::new(group.to_owned(), cooldown, checks, cooling, named);
    let mut plain = rejected(429, error.message);
    plain.cooldown_seconds = Some(error.cooldown_time);
    plain.error_type = Some(error.error_type.wire_name().to_owned());
    plain
}
type Pool<'id> = (&'id Found, &'id [Spec], LookupRequest<'id>, Catalog<'id>);
async fn installed(server: &ServerState, raw: Option<&JsonValue>, pool: Pool<'_>) -> Option<Pick> {
    let ((found, allowed, lookup, query), chat) = (pool, &server.executor);
    allowed.first()?;
    let (now, zones) = period_inputs(server);
    let (group, authority) = (&found.group, lookup.authority);
    let unreserved = reserved_deployments(group, allowed, authority.team_id, now, &zones);
    let available = match &found.candidates {
        Candidates::Single(_) => unreserved,
        Candidates::Pool(_) => unreserved
            .and_then(|rows| filter_team_based_models(rows, authority, lookup.model))
            .map(without_blocked),
    };
    let open = match available {
        Err(error) => {
            let message = chat.redactor.redact_internal_details(&error.to_string());
            return Some(Err(rejected(400, message)));
        }
        Ok(rows) if rows.is_empty() => return Some(Err(exhausted(server, group, query).await)),
        Ok(rows) => get_order_filtered_deployments(rows, None),
    };
    let saved = raw.and_then(|all| all.get(group));
    let selected = match &found.candidates {
        Candidates::Single(row) if credentials::is_deployment_blocked(row) => {
            let message =
                format!("Model '{group}' is currently paused and cannot accept requests.");
            return Some(Err(rejected(503, message)));
        }
        Candidates::Single(row) => row.as_ref(),
        Candidates::Pool(_) => open.get(pick_pool(chat, saved, &open)?)?,
    };
    match resolve(server, selected) {
        Ok((row, settings)) => Some(Ok((row, Some(settings)))),
        Err(error) => {
            tracing::warn!(cause = %chat.redactor.redact_internal_details(&error.to_string()));
            let message = "the embedding deployment could not be decoded".to_owned();
            Some(Err(rejected(500, message)))
        }
    }
}
fn pick_pool(chat: &ChatExecutor, saved: Option<&JsonValue>, open: &[Spec]) -> Option<usize> {
    let ids = open.iter().map(|row| row.id().unwrap_or_default());
    let weighted: Vec<_> = ids.zip(weights(open).ok()?).collect();
    let scoped = saved.and_then(|value| serde_json::from_value(value.clone()).ok());
    let mut random = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    select(&weighted, &scoped.unwrap_or_default(), &mut *random).ok()
}
