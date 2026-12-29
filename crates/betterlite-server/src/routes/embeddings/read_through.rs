use crate::api::llm_api_exception::{self as api, convert::Raised};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::failure_logging::route_exit;
use crate::routing::{router_weights::Scope, routing_budgets::period_inputs};
use crate::state::ServerState;
use betterlite_auth::model_grant_intersection::token::GrantToken;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::error::ModelBlockedError as Blocked;
use betterlite_models::{decisions::Json, deployment_filters::get_order_filtered_deployments};
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::access_windows::team::filter_team_based_models;
use betterlite_router::catalog_queries::CatalogQueries as Queries;
use betterlite_router::cooldown_state::{filter::all_blocked, record as ttl};
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::types::{self, Candidates, CatalogMatch, LookupRequest};
use betterlite_router::deployment_credentials::selection as credentials;
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::router_core::{candidates, no_deployment::NoDeployment};
use betterlite_router::router_predicates::source_text::source_text;
use betterlite_router::routing_value_store::RouteKey;
use betterlite_router::simple_shuffle::scoped::select;
use std::sync::{Arc, PoisonError};

use super::vertex::{Selected, Settings, resolve, startup_settings};
use super::{Dispatch, EmbeddingState, Hooked, NoRules, TracingCallLog, internal_message, render};
use crate::route_read_through::route_with_read_through;
use crate::routing::router_weights;
use axum::response::Response;
use betterlite_core::operation::embedding::{self, EmbeddingCall, EmbeddingCallInput as Input};
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::{deployment::ChatDeployment, execution::ChatExecutor};
use betterlite_provider::provider::embedding::Adapter;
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
    let attempt = async move || {
        let name = model_text.as_deref();
        let endpoint = route_endpoint("aembedding").unwrap_or("aembedding");
        let picked = match target.clone() {
            Some(input) => admitted(input, name.unwrap_or_default(), &scope).await,
            None => scope.pick(&executor).ok().map(|it| Ok((it.clone(), None))),
        };
        picked.ok_or_else(|| ProxyModelNotFoundError::new(endpoint, name.unwrap_or("None"), true))
    };
    let redactor = &state.executor.redactor;
    route_with_read_through(model, state.read_through.as_deref(), attempt)
        .await
        .map_err(|error| NotFound(redactor.redact_internal_details(&error.detail.error)))
}
pub(super) fn not_found_response(not_found: NotFound, call_id: &str) -> Response {
    let mut route = embedding::EmbeddingRoute::internal(not_found.0.clone());
    route.failure.status = ProxyModelNotFoundError::STATUS.as_u16();
    "invalid_request_error".clone_into(&mut route.failure.error_type);
    render(route, call_id, None, Some(not_found.0))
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
                return Err(Box::new(refusal(state, step, error, id).await));
            };
            settings.mock = client.or(settings.mock);
            let log = Arc::new(TracingCallLog);
            state.dispatch = Arc::new(Dispatch::new(vec![row.clone()], Arc::new(NoRules), log));
            let has = |name: &str| hook.data.get(name).is_some_and(|item| !item.is_null());
            let conflicts = Adapter::select(&row, &state.executor.model_cost)
                .filter(|(adapter, _)| matches!(adapter, Adapter::Bedrock))
                .map(|(_, backend)| settings.defaults.bedrock_overrides(backend, &has));
            let selected = Selected(state.clone(), Arc::clone(server), settings);
            state.calls = match conflicts {
                None | Some((false, false)) => Arc::new(selected),
                Some(other) => Arc::new(Bedrock(selected, other)),
            };
            Ok(row)
        }
        Ok(Ok((row, None))) => Ok(row),
        Ok(Err(raised)) => Err(Box::new(refusal(state, step, raised, id).await)),
        Err(missing) => Err(Box::new(not_found_response(missing, id))),
    }
}
type Outcome = Result<embedding::EmbeddingResult, embedding::EmbeddingFailure>;
struct Bedrock(Selected, (bool, bool));
#[async_trait::async_trait]
impl EmbeddingCall for Bedrock {
    async fn embed(&self, call: Input<'_>) -> Outcome {
        let Self(selected, (format, dimensions)) = self;
        let request = &mut call.request.clone();
        request.encoding_format = request.encoding_format.filter(|_| !*format);
        request.dimensions = request.dimensions.filter(|_| !*dimensions);
        selected.embed(Input { request, ..call }).await
    }
}
type Rejection = Box<api::PlainFailure>;
fn rejected(code: u16, message: String) -> Rejection {
    Box::new(api::PlainFailure::from(Raised {
        status: Some(code),
        message,
    }))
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
    let authority = types::Authority {
        team_id: owner.as_deref().filter(|team| !team.is_empty()),
        proxy_admin,
    };
    let (view, indexes) = (router.catalog_snapshot(), router.indexes_snapshot());
    let lookup = LookupRequest {
        model: requested,
        specific_deployment: false,
        authority,
    };
    let (query, name) = (|| router.catalog_queries(&view, &indexes), Some(requested));
    let mut resolved = router.resolve_candidates(&view, &indexes, &lookup);
    let check = |found| grant(found, (lookup, grants), &query());
    let allowed = resolved.as_mut().map_or(Some(Vec::new()), check)?;
    let listed = query().lookup.get_model_list(name, authority.team_id);
    if listed.is_ok_and(|rows| all_blocked(&rows)) {
        let (model, status) = (requested.to_owned(), Blocked::STATUS.as_u16());
        return Some(Err(rejected(status, Blocked { model }.to_string())));
    }
    let found = match resolved {
        Ok(found) => found,
        Err(LookupError::NoHealthyDeployments { .. }) => return None,
        Err(error) => return Some(Err(rejected(400, error.to_string()))),
    };
    installed(&server, saved.as_ref(), (&found, &allowed, lookup, &query)).await
}
type Grants<'key> = (LookupRequest<'key>, access::KeyGrants);
fn grant(found: &mut CatalogMatch, (req, key): Grants<'_>, db: &Queries<'_>) -> Option<Vec<Spec>> {
    let model = match &mut found.candidates {
        Candidates::Single(row) => (req.authority.proxy_admin
            || credentials::deployment_usable_by_team(row, req.authority.team_id))
        .then_some(req.model)?,
        // Pattern lookup substitutes request text into the provider model before dispatch.
        Candidates::Pool(rows) => {
            let group = found.group.as_str();
            rows.retain(|row| {
                let public = text(&row.model_info, "team_public_model_name");
                row.model_name == group
                    || (!row.model_name.contains('*')
                        && public.is_none_or(|name| name == group || !name.contains('*')))
            });
            group
        }
    };
    let request = access::AccessFilterRequest {
        model,
        deployments: found.candidates.deployments(),
        metadata: Some(&key),
        litellm_metadata: None,
        team_id: req.authority.team_id,
    };
    access::filter_by_access_groups(&request, db.access_groups, &db.lookup).ok()
}
type Query<'row> = &'row (dyn Fn() -> Queries<'row> + Sync);
async fn exhausted(server: &ServerState, group: &str, query: Query<'_>) -> Rejection {
    let ids = |name| {
        let values = query().lookup.get_model_ids(name, false);
        let text_id = |item| match item {
            Json::Text(id) => id,
            other => source_text(&other),
        };
        values.into_iter().map(text_id).collect::<Vec<_>>()
    };
    let (named, mut active, sections) = (ids(Some(group)), Vec::new(), &server.config.sections);
    if let Some(runtime) = &server.token_limits {
        let (all, cache) = (ids(None), &runtime.cooldowns.cooldowns);
        let mut records = cache.local_records(&all).unwrap_or_default();
        // A Redis read reservation can outlive the local entry. Read misses in one batch.
        let slots = all.iter().zip(&mut records);
        let gaps = slots.filter(|(_, row)| row.is_none());
        let parse = |id| RouteKey::parse(&format!("{}{id}{}", ttl::KEY_PREFIX, ttl::KEY_SUFFIX));
        let pending = gaps.filter_map(|(id, slot)| Some((parse(id).ok()?, slot)));
        let (keys, missing): (Vec<_>, Vec<_>) = pending.unzip();
        if let Some(store) = runtime.io.remote.as_ref().filter(|_| !keys.is_empty())
            && let Ok(shared) = store.batch_get_json(&keys).await
        {
            for (slot, record) in missing.into_iter().zip(shared.value) {
                *slot = record;
            }
        }
        let answered = cache.active_from_results(&all, &records);
        active = answered.unwrap_or_default();
    }
    let members = active.iter().filter(|item| named.contains(&item.model_id));
    let times = members.map(|item| item.record.cooldown_time);
    let default = sections.cooldown_decisions.cooldown_time;
    let cooldown = times.reduce(f64::min).unwrap_or(default);
    let cooling = active.into_iter().map(|item| item.model_id).collect();
    let checks = sections.static_eligibility.enable_pre_call_checks;
    let error = NoDeployment::new(group.to_owned(), cooldown, checks, cooling, named);
    let mut plain = rejected(429, error.message);
    plain.cooldown_seconds = Some(error.cooldown_time);
    plain.error_type = Some(error.error_type.wire_name().to_owned());
    plain
}
type Pool<'a> = (&'a CatalogMatch, &'a [Spec], LookupRequest<'a>, Query<'a>);
async fn installed(server: &ServerState, raw: Option<&JsonValue>, pool: Pool<'_>) -> Option<Pick> {
    let ((found, allowed, lookup, query), chat) = (pool, &server.executor);
    allowed.first()?;
    let ((now, zones), group, authority) = (period_inputs(server), &found.group, lookup.authority);
    let unreserved = reserved_deployments(group, allowed, authority.team_id, now, &zones);
    let available = match &found.candidates {
        Candidates::Single(_) => unreserved,
        Candidates::Pool(_) => unreserved
            .and_then(|rows| filter_team_based_models(rows, authority, lookup.model))
            .map(candidates::without_blocked),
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
    let weighted: Vec<_> = ids.zip(candidates::weights(open).ok()?).collect();
    let scoped = saved.and_then(|value| serde_json::from_value(value.clone()).ok());
    let mut random = chat.random.lock().unwrap_or_else(PoisonError::into_inner);
    select(&weighted, &scoped.unwrap_or_default(), &mut *random).ok()
}
