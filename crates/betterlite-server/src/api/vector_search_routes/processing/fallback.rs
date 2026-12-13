mod attempt;
mod controls;
mod tests;

use futures_util::future::BoxFuture;
use num_traits::ToPrimitive as _;
use std::{collections::BTreeMap, time::Instant};

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::view::{Deployment, DeploymentView, ModelGroupAlias};
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::fallback_budget::enforced_by_general_settings;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::fallback_attempts::engine::attempts::run_async_fallback;
use betterlite_router::fallback_attempts::engine::{
    AttemptState, ChainHop, FailedHop, FallbackRun, FallbackSuccessors, RetrySettings, Walk,
    async_function_with_fallbacks,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::fallback_plans::plan::{RequestOverrides, resolve_chain, select_chains};
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::routing_timeouts::plan::{DeploymentTimeouts, RequestTimeouts, TimeoutPlan};
use betterlite_router::routing_timeouts::seconds::Seconds;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rand::{Rng, rngs::StdRng};
use serde::Deserialize;

use self::attempt::Search;
use self::controls::Controls;
use super::{Call, Failure, ProviderFailure};
use crate::app::spend::cli_writer_store;
use crate::routing::fallback_attempts::{FallbackAccess, FallbackBudget};
use crate::routing::{retry_policy, routing_timeouts};
use crate::state::ServerState;

#[derive(Deserialize)]
struct AccessInfo {
    access_groups: Option<Vec<String>>,
    team_id: Option<String>,
    team_public_model_name: Option<String>,
}

#[rustfmt::skip]
fn access_view(router: &ProxyRouter, server: &ServerState) -> Result<DeploymentView, Failure> {
    let mut view = DeploymentView::default();
    for row in &router.catalog_snapshot().models {
        let info: AccessInfo = serde_json::to_value(&row.model_info).and_then(serde_json::from_value)
            .map_err(|error| Failure::Provider(ProviderFailure::status(500, error.to_string())))?;
        view.deployments.push(Deployment {
            model_name: row.model_name.clone(), access_groups: info.access_groups.unwrap_or_default(),
            team_id: info.team_id, team_public_model_name: info.team_public_model_name,
        });
    }
    for (name, alias) in &server.config.sections.deployment_catalog.model_group_alias {
        view.model_group_alias.insert(name.clone(), ModelGroupAlias { model: alias.model.clone(), hidden: alias.hidden });
    }
    Ok(view)
}

#[rustfmt::skip]
pub(super) async fn search(call: &mut Call<'_>, data: Object, random: &mut StdRng) -> Result<Json, Failure> {
    let server = &call.state.server;
    let ports = server.virtual_key_auth.central_ports.install(server, || cli_writer_store(server), &server.auth_key_lookup.tasks)
        .ok_or_else(|| Failure::Provider(ProviderFailure::status(500, "fallback checks unavailable".to_owned())))?;
    let services = &ports.collaborators;
    let view = access_view(call.router, server)?;
    let context = ModelAccessContext {
        view: Some(&view), provider: services.provider.as_ref(), global_model_aliases: &services.global_model_aliases,
        compaction: None, max_recurse_depth: server.auth_model_patterns.max_recurse_depth,
    };
    let admission = ports.member_checks.admission(&context);
    let deps = ResolvedDeps {
        teams: Some(&ports.team_lookup), projects: Some(&ports.org), admission: Some(&admission),
        now: (ports.member_checks.clock)().timestamp().to_f64().unwrap_or_default(),
    };
    let access = FallbackAccess { is_enforced: server.auth_model_grants.enforce_fallback_model_access, context: &context, deps: &deps };
    let sections = &server.config.sections;
    let mut settings = SettingsStore::from(Section::GeneralSettings);
    settings.load_yaml(BTreeMap::from([
        ("enforce_fallback_budget".to_owned(), JsonValue::Bool(sections.fallback_budget.enforce_fallback_budget)),
        ("apply_user_budget_to_team_keys".to_owned(), JsonValue::Bool(sections.auth_common_checks.apply_user_budget_to_team_keys)),
    ]));
    let budget = FallbackBudget {
        is_enforced: enforced_by_general_settings, settings: &settings,
        spend: services.spend.as_ref(), catalog: Some(services.pricing.as_ref()),
    };
    let controls = Controls::read(&data, call.key)?;
    let mut source = Search { call, data, original: None };
    Box::pin(execute(&mut source, random, controls, &access, &budget)).await
}

#[rustfmt::skip]
async fn execute(source: &mut Search<'_, '_>, random: &mut StdRng, controls: Controls, access: &FallbackAccess<'_>, budget: &FallbackBudget<'_>) -> Result<Json, Failure> {
    let router = source.call.router;
    let context = router.lookup.resolution();
    let names = ProviderNames {
        catalog: context.catalog, known_model_names: context.known_model_names, custom_providers: context.custom_providers,
        registry: &context.registry, environment: context.environment,
    };
    let sections = &source.call.state.server.config.sections;
    let retries = retry_policy::resolve(&sections.retry_policy);
    let timeouts = routing_timeouts::resolve(&sections.routing_timeouts).map_err(|error| Failure::Invalid(error.to_string()))?;
    let request = RequestTimeouts {
        stream: false, stream_timeout: None,
        timeout: source.data.get("timeout").and_then(JsonValue::as_f64).map(Seconds),
        request_timeout: source.data.get("request_timeout").and_then(JsonValue::as_f64).map(Seconds),
    };
    let plan = TimeoutPlan::new(Instant::now(), &timeouts.router, &request, &DeploymentTimeouts::default())
        .map_err(|error| Failure::Invalid(error.to_string()))?;
    let run = FallbackRun {
        settings: &sections.fallback_plans, names: &names, access: Some(access), budget: Some(budget), observers: &[],
        retry: RetrySettings { router_num_retries: retries.num_retries, policies: &retries.policies, backoff: retries.backoff, plan: &plan },
    };
    // Prove Send using HopSource's dispatch bound before Axum checks the handler
    // across the lifetimes of the borrowed request and its individual attempts.
    let outcome = run_attempts(source, controls, &run, random).await;
    match outcome {
        Ok(Response::Object(mut body)) => {
            body.shift_remove("_hidden_params");
            Ok(Json::Object(body))
        }
        Ok(Response::Absent | Response::Attributed(_) | Response::Opaque | Response::Stream) => Err(Failure::Provider(ProviderFailure::status(500, "invalid vector search response".to_owned()))),
        Err(error) => Err(source.original.take().unwrap_or_else(|| {
            if matches!(error, FallbackError::Timeout(_)) { Failure::Timeout } else { Failure::Invalid(error.to_string()) }
        })),
    }
}

struct Successors<'plan> {
    overrides: Option<&'plan [FallbackChainEntry]>,
}

#[async_trait]
impl FallbackSuccessors for Successors<'_> {
    #[rustfmt::skip]
    async fn fallback_after_failure<S, R>(&mut self, source: &mut S, walk: &mut Walk<'_, '_>, failed: FailedHop<'_>, random: &mut R) -> Result<Response, FallbackError>
    where S: HopSource + Send, R: Rng + Send {
        let metadata = request_metadata(failed.request);
        if fallbacks_disabled_for_request(&metadata, false) {
            return Err(failed.error);
        }
        // Only a reservation can recover from a catalog failure. Access denials stay closed.
        if let FallbackError::Routing(error) = &failed.error
            && !matches!(error.as_ref(), RoutingError::Catalog(CatalogLookupError::Reserved { .. })) {
            return Err(failed.error);
        }
        if let FallbackError::Provider(error) = &failed.error
            && matches!(error.as_ref(), ErrorClass::Unclassified(_)) {
            return Err(failed.error);
        }
        let groups = fallback_lookup_groups(&metadata, failed.group.as_deref());
        let request = RequestOverrides {
            fallbacks: self.overrides, depth: failed.depth, context_window_fallbacks: None,
            content_policy_fallbacks: None, num_retries: None, model_group_retry_policy: None,
        };
        let plans = select_chains(walk.run.settings, &request);
        let Some(chain) = resolve_chain(plans.ordinary, &groups, walk.run.names, &walk.state.attempted) else {
            return Err(failed.error);
        };
        let hop = ChainHop { failed, chain: &chain.targets };
        Box::pin(run_async_fallback(source, self, hop, walk, random)).await
    }
}

#[rustfmt::skip]
fn run_attempts<'run, S>(source: &'run mut S, mut controls: Controls, run: &'run FallbackRun<'_>, random: &'run mut StdRng) -> BoxFuture<'run, Result<Response, FallbackError>>
where S: HopSource + Send {
    Box::pin(async move {
        let mut walk = Walk { state: &mut AttemptState::default(), run };
        let mut successors = Successors { overrides: controls.overrides.as_deref() };
        async_function_with_fallbacks(source, &mut successors, &mut controls.request, &mut walk, random).await
    })
}
