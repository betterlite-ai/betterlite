use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::{
    Collaborators, DeploymentRouteGate, RequestState,
};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_common_checks::run_common_checks;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::{
    ProviderInference, UnresolvedProviderInference,
};
use betterlite_auth::auth_tenant_budgets::{TenantAdmission, TenantSources};
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::TeamAdmission;
use rust_decimal::Decimal;

use super::StageExtras;
use super::ports::{CoreMetadata, HeaderTrace};
use super::rule::CommonChecksRule;
use crate::auth::auth_identity::StageFailure;
use crate::auth::current_spend::spend_failure_exception;

static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

static ROUTE_GATE: DeploymentRouteGate = DeploymentRouteGate;

static UNCONFIGURED_READER: UnconfiguredReader = UnconfiguredReader;

struct Checks<'stage> {
    teams: &'stage TeamAdmission<'stage>,
    tenant: &'stage TenantAdmission<'stage>,
    sources: &'stage TenantSources<'stage>,
}

struct Ports<'stage> {
    metadata: &'stage CoreMetadata,
    trace: &'stage HeaderTrace,
    route_gate: &'stage DeploymentRouteGate,
}

pub(super) async fn run_checks(
    request: &mut RequestState<'_>,
    rule: &CommonChecksRule,
    extras: &StageExtras<'_>,
    max_recurse_depth: i64,
) -> Result<(), CommonChecksError> {
    let models = model_context(rule, max_recurse_depth);
    let teams = rule.teams.admission(&models);
    let tenant = tenant_admission(rule);
    let sources = tenant_sources(extras, rule);
    let metadata = CoreMetadata;
    let trace = HeaderTrace;
    let checks = Checks {
        teams: &teams,
        tenant: &tenant,
        sources: &sources,
    };
    let ports = Ports {
        metadata: &metadata,
        trace: &trace,
        route_gate: &ROUTE_GATE,
    };
    let deps = collaborators(extras, rule, &models, &checks, &ports);
    Box::pin(run_common_checks(request, &deps)).await?;
    Ok(())
}

fn model_context(rule: &CommonChecksRule, max_recurse_depth: i64) -> ModelAccessContext<'_> {
    let provider: &dyn ProviderInference = rule.provider.as_deref().unwrap_or(&UNRESOLVED_PROVIDER);
    ModelAccessContext {
        view: rule.view.as_deref(),
        global_model_aliases: &rule.global_model_aliases,
        compaction: None,
        provider,
        max_recurse_depth,
    }
}

fn tenant_admission(rule: &CommonChecksRule) -> TenantAdmission<'_> {
    TenantAdmission {
        reader: rule
            .tenant
            .reader
            .as_deref()
            .unwrap_or(&UNCONFIGURED_READER),
        alerts: rule.tenant.alerts.as_deref(),
    }
}

fn tenant_sources<'stage>(
    extras: &'stage StageExtras<'stage>,
    rule: &'stage CommonChecksRule,
) -> TenantSources<'stage> {
    TenantSources {
        database: extras.database,
        organizations: rule.tenant.organizations.as_deref(),
        cache: rule.tenant.cache.as_deref(),
        tags: rule.tenant.tags.as_deref(),
        groups: rule.tenant.groups.as_deref(),
    }
}

fn collaborators<'stage>(
    extras: &'stage StageExtras<'stage>,
    rule: &'stage CommonChecksRule,
    models: &'stage ModelAccessContext<'stage>,
    checks: &'stage Checks<'stage>,
    ports: &'stage Ports<'stage>,
) -> Collaborators<'stage> {
    Collaborators {
        resolver: extras.resolver,
        pricing: rule.catalog.as_deref(),
        team_lookup: rule.team_lookup.as_deref(),
        models,
        teams: checks.teams,
        tenant_sources: checks.sources,
        tenant: checks.tenant,
        grants: rule.grant.sources.as_deref(),
        serving: rule.grant.groups.as_deref(),
        metadata: ports.metadata,
        trace: ports.trace,
        user_alerts: rule.user_alerts.as_deref(),
        end_user_budget: rule.end_user_budget.as_deref(),
        registry: rule.registry.as_ref(),
        agent_access: rule.agent_access.as_deref(),
        route_gate: ports.route_gate,
        route_registry: extras.route_registry,
        admin_only_routes: extras.admin_only_routes,
        team_allowed_routes: extras.team_allowed_routes,
        user_id_query: extras.user_id_query,
        team_org: rule.team_org.as_deref(),
        route_template: extras.route_template,
        resources: rule.resources.as_deref(),
        tools: extras.tools,
    }
}

pub(super) fn store_token(rule: &CommonChecksRule, token: Option<UserAPIKeyAuth>) {
    if let Some(updated) = token {
        let applied = &rule.tenant.applied;
        *applied.lock().unwrap_or_else(PoisonError::into_inner) = Some(updated);
    }
}

pub(super) fn stage_failure(error: CommonChecksError) -> StageFailure {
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
