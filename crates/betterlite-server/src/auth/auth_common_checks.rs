use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::MatchedPath;
use axum::http::{Request, header};
use betterlite_auth::auth_common_checks::context::{
    Collaborators, DeploymentRouteGate, RequestState, UserBudget,
};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_common_checks::run_common_checks;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::{
    ProviderInference, UnresolvedProviderInference,
};
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::auth_tenant_budgets::{TenantAdmission, TenantSources};
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use self::rule::{CommonChecksRule, CommonChecksStageInput};
use crate::auth::auth_common_checks::ports::{CoreMetadata, HeaderTrace};
use crate::auth::auth_identity::{AuthContext, StageFailure, StageInput};
use crate::auth::auth_key_lookup::key_headers::headers_json;
use crate::auth::auth_model_patterns::max_recurse_depth_for_request;
use crate::auth::current_spend::spend_failure_exception;
use crate::auth::request_body_safety::request_object;
use crate::auth::{default_resolver, query_json};
use crate::error_body::AuthenticationFailure;
use crate::state::ServerState;

mod ports;
mod rule;
mod tests;

static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

// the authentication service inserts the rule once it resolved the caller; without one the stage is inert
pub(crate) fn stage_input(
    request: &Request<Body>,
    authenticated: Option<&AuthContext>,
    body: Option<&Bytes>,
) -> Result<StageInput, StageFailure> {
    let context = authenticated
        .cloned()
        .ok_or(AuthenticationFailure::Missing)?;
    let rule = request.extensions().get::<Arc<CommonChecksRule>>().cloned();
    let state = request.extensions().get::<Arc<ServerState>>();
    let (admin_only_routes, team_allowed_routes, route_registry) = server_routes(state);
    let (database, tools) = match state {
        Some(state) => (
            state.auth_tenant_budgets.database,
            state.auth_policy_support.extractors.clone(),
        ),
        None => (false, None),
    };
    let settings = state.map_or_else(CommonSettings::default, |state| {
        *state.auth_common_checks.settings
    });
    let pricing_settings = state.map_or_else(PricingSettings::default, |state| {
        *state.auth_pricing.settings
    });
    Ok(StageInput::AuthCommonChecks(Box::new(
        CommonChecksStageInput {
            context,
            rule,
            route: request.uri().path().to_owned(),
            method: Some(request.method().as_str().to_uppercase()),
            body: request_body(request, body),
            headers: headers_json(request.headers()),
            query: query_json(request.uri().query()),
            trace_headers: trace_headers(request),
            path_params: BTreeSet::new(),
            team_id: None,
            settings,
            pricing_settings,
            resolver: resolver_for(request),
            max_recurse_depth: max_recurse_depth_for_request(request),
            database,
            route_template: request
                .extensions()
                .get::<MatchedPath>()
                .map(|matched| matched.as_str().to_owned()),
            tools,
            admin_only_routes,
            team_allowed_routes,
            route_registry,
            user_id_query: query_user_id(request.uri().query()),
        },
    )))
}

pub(crate) async fn prefetched(
    mut stage: Box<CommonChecksStageInput>,
) -> Result<StageInput, StageFailure> {
    prefetch(&mut stage).await.map_err(stage_failure)?;
    Ok(StageInput::AuthCommonChecks(stage))
}

// common_checks over the rows the rule resolved and the collaborators the state wired
pub(crate) async fn prefetch(stage: &mut CommonChecksStageInput) -> Result<(), CommonChecksError> {
    let Some(rule) = stage.rule.as_deref() else {
        return Ok(());
    };
    let mut token = rule.auth.clone();
    let user_budget = rule.user.as_ref().and_then(UserBudget::from_row);
    let mut request = RequestState {
        route: &stage.route,
        method: stage.method.as_deref(),
        headers: Some(&stage.headers),
        query: Some(&stage.query),
        endpoint_marker: None,
        path_params: &stage.path_params,
        team_id: stage.team_id.as_deref(),
        body: &mut stage.body,
        token: token.as_mut(),
        team: rule.team.as_ref(),
        team_cached: rule.team_cached.as_ref(),
        project: rule.project.as_ref(),
        user: rule.user.as_ref(),
        user_budget,
        end_user: rule.end_user.as_ref(),
        global_spend: rule.global_spend,
        skip_budget_checks: rule.skip_budget_checks,
        settings: stage.settings,
        pricing_settings: stage.pricing_settings,
        trace_headers: &stage.trace_headers,
    };
    let provider: &dyn ProviderInference = rule.provider.as_deref().unwrap_or(&UNRESOLVED_PROVIDER);
    let models = ModelAccessContext {
        view: rule.view.as_deref(),
        global_model_aliases: &rule.global_model_aliases,
        compaction: None,
        provider,
        max_recurse_depth: stage.max_recurse_depth,
    };
    let teams = rule.teams.admission(&models);
    let unconfigured = UnconfiguredReader;
    let tenant = TenantAdmission {
        reader: rule.tenant.reader.as_deref().unwrap_or(&unconfigured),
        alerts: rule.tenant.alerts.as_deref(),
    };
    let sources = TenantSources {
        database: stage.database,
        organizations: rule.tenant.organizations.as_deref(),
        cache: rule.tenant.cache.as_deref(),
        tags: rule.tenant.tags.as_deref(),
        groups: rule.tenant.groups.as_deref(),
    };
    let metadata = CoreMetadata;
    let trace = HeaderTrace;
    let route_gate = DeploymentRouteGate;
    let deps = Collaborators {
        resolver: stage.resolver.as_ref(),
        pricing: rule.catalog.as_deref(),
        team_lookup: rule.team_lookup.as_deref(),
        models: &models,
        teams: &teams,
        tenant_sources: &sources,
        tenant: &tenant,
        grants: rule.grant.sources.as_deref(),
        serving: rule.grant.groups.as_deref(),
        metadata: &metadata,
        trace: &trace,
        user_alerts: rule.user_alerts.as_deref(),
        end_user_budget: rule.end_user_budget.as_deref(),
        registry: rule.registry.as_ref(),
        agent_access: rule.agent_access.as_deref(),
        route_gate: &route_gate,
        route_registry: &stage.route_registry,
        admin_only_routes: &stage.admin_only_routes,
        team_allowed_routes: &stage.team_allowed_routes,
        user_id_query: stage.user_id_query.as_deref(),
        team_org: rule.team_org.as_deref(),
        route_template: stage.route_template.as_deref(),
        resources: rule.resources.as_deref(),
        tools: stage.tools.as_deref(),
    };
    run_common_checks(&mut request, &deps).await?;
    if let Some(token) = token {
        *rule
            .tenant
            .applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(token);
    }
    Ok(())
}

fn stage_failure(error: CommonChecksError) -> StageFailure {
    match error {
        CommonChecksError::Failure(failure) => StageFailure::AuthCommonChecks(Box::new(
            as_proxy_exception(&failure).exception().clone(),
        )),
        CommonChecksError::Proxy(exception) => StageFailure::AuthCommonChecks(exception),
        CommonChecksError::Spend(failure) => {
            StageFailure::AuthCommonChecks(Box::new(spend_failure_exception(&failure)))
        }
    }
}

// the registered routes, team routes and admin-only list the final route check reads
fn server_routes(
    state: Option<&Arc<ServerState>>,
) -> (Vec<String>, Vec<String>, PassThroughRegistry) {
    state.map_or_else(
        || {
            (
                Vec::new(),
                Vec::new(),
                PassThroughRegistry {
                    root_path: String::new(),
                    registrations: Vec::new(),
                },
            )
        },
        |state| {
            (
                state.auth_route_policy.admin_only_routes.clone(),
                state.virtual_key_routes.team_allowed_routes.clone(),
                state.virtual_key_routes.registry_snapshot(),
            )
        },
    )
}

// LiteLLM reads the parsed JSON or form body the auth chain already buffered
fn request_body(request: &Request<Body>, body: Option<&Bytes>) -> JsonObject {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let Some(bytes) = body else {
        return JsonObject::new();
    };
    request_object(bytes, content_type).unwrap_or_default()
}

// the trace headers B1105 reads, name to value, with an unreadable value dropped
fn trace_headers(request: &Request<Body>) -> IndexMap<String, String> {
    request
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

// Starlette's query_params.get: the last value of a repeated name wins
fn query_user_id(query: Option<&str>) -> Option<String> {
    let mut user_id = None;
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if name == "user_id" {
            user_id = Some(value.into_owned());
        }
    }
    user_id
}

fn resolver_for(request: &Request<Body>) -> Arc<RequestModelResolver> {
    request
        .extensions()
        .get::<Arc<RequestModelResolver>>()
        .map_or_else(default_resolver, Arc::clone)
}

// a rule without a reader cannot verify spend, which raises the 503
struct UnconfiguredReader;

#[async_trait]
impl SpendReader for UnconfiguredReader {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Err(SpendReadError::Unverifiable {
            counter_key: query.counter_key.to_owned(),
        })
    }
}
