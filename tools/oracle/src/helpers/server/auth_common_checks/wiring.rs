use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_common_checks::context::{
    Collaborators, DeploymentRouteGate, RequestState,
};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_common_checks::run_common_checks;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::{
    ProviderInference, UnresolvedProviderInference,
};
use betterlite_auth::auth_request_models::catalog::{EmptyCatalog, RequestModelResolver};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_tenant_budgets::{TenantAdmission, TenantSources};
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use indexmap::IndexMap;

use super::Check;
use super::doubles::{Environment, NoDecoders, lookup};

const CHAT_ROUTE: &str = "/v1/chat/completions";

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

static EMPTY_ROUTES: PassThroughRegistry = PassThroughRegistry {
    root_path: String::new(),
    registrations: Vec::new(),
};

static ROUTE_GATE: DeploymentRouteGate = DeploymentRouteGate;

pub(super) async fn run_check(check: &Check) -> Result<(), CommonChecksError> {
    let environment = Arc::new(Environment {
        membership: check.membership.clone(),
        access_group: check.access_group.clone(),
    });
    let team_lookup = lookup(&environment);
    let mut token = build_token(check)?;
    let registry = build_registry(check);
    let mut body = build_body(check);
    let resolver = build_resolver();
    let aliases = BTreeMap::new();
    let models = build_models(&aliases, &UNRESOLVED);
    let admissions = bases(&environment, &models);
    let path_params = BTreeSet::new();
    let trace_headers = IndexMap::new();
    let wiring = Wiring {
        environment: &environment,
        lookup: &team_lookup,
        resolver: &resolver,
        models: &models,
        bases: &admissions,
        registry: &registry,
    };
    let mut request = build_request(
        check,
        &mut body,
        token.as_mut(),
        &path_params,
        &trace_headers,
    );
    let deps = wiring.deps();
    run_common_checks(&mut request, &deps).await?;
    Ok(())
}

// the admissions one check reads: the scripted environment answers every budget source
struct Bases<'run> {
    teams: TeamAdmission<'run>,
    tenant: TenantAdmission<'run>,
    sources: TenantSources<'run>,
}

// the collaborators one check reads, borrowed apart so the request keeps the body and the token
struct Wiring<'run> {
    environment: &'run Environment,
    lookup: &'run TeamLookup,
    resolver: &'run RequestModelResolver,
    models: &'run ModelAccessContext<'run>,
    bases: &'run Bases<'run>,
    registry: &'run AgentRegistry,
}

impl Wiring<'_> {
    fn deps(&self) -> Collaborators<'_> {
        Collaborators {
            resolver: self.resolver,
            pricing: None,
            team_lookup: Some(self.lookup),
            models: self.models,
            teams: &self.bases.teams,
            tenant_sources: &self.bases.sources,
            tenant: &self.bases.tenant,
            grants: None,
            serving: Some(self.environment),
            metadata: self.environment,
            trace: self.environment,
            user_alerts: None,
            end_user_budget: None,
            registry: self.registry,
            agent_access: Some(self.environment),
            route_gate: &ROUTE_GATE,
            route_registry: &EMPTY_ROUTES,
            admin_only_routes: &[],
            team_allowed_routes: &[],
            user_id_query: None,
            team_org: Some(self.environment),
            route_template: None,
            resources: Some(self.environment),
            tools: None,
        }
    }
}

fn build_token(check: &Check) -> Result<Option<UserAPIKeyAuth>, CommonChecksError> {
    check
        .token
        .clone()
        .map(|fields| UserAPIKeyAuth::construct(AuthInput::Dict(fields)))
        .transpose()
        .map_err(|error| CommonChecksError::other(error.to_string()))
}

fn build_registry(check: &Check) -> AgentRegistry {
    let registry = AgentRegistry::default();
    if let Some(agent) = &check.agent {
        registry.register_agent(agent.clone());
    }
    registry
}

fn build_body(check: &Check) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("model".to_owned(), Json::Text(check.model.clone()));
    body
}

fn build_resolver() -> RequestModelResolver {
    RequestModelResolver {
        catalog: Arc::new(EmptyCatalog),
        decoders: Arc::new(NoDecoders),
    }
}

const fn build_models<'run>(
    aliases: &'run BTreeMap<String, String>,
    provider: &'run dyn ProviderInference,
) -> ModelAccessContext<'run> {
    ModelAccessContext {
        view: None,
        global_model_aliases: aliases,
        compaction: None,
        provider,
        max_recurse_depth: 5,
    }
}

fn bases<'run>(
    environment: &'run Environment,
    models: &'run ModelAccessContext<'run>,
) -> Bases<'run> {
    let teams = TeamAdmission {
        reader: environment,
        memberships: environment,
        defaults: environment,
        member_alerts: None,
        team_alerts: None,
        durations: environment,
        models,
        now: Utc::now(),
    };
    let tenant = TenantAdmission {
        reader: environment,
        alerts: None,
    };
    let sources = TenantSources {
        database: false,
        organizations: None,
        cache: None,
        tags: None,
        groups: None,
    };
    Bases {
        teams,
        tenant,
        sources,
    }
}

fn build_request<'run>(
    check: &'run Check,
    body: &'run mut JsonObject,
    token: Option<&'run mut UserAPIKeyAuth>,
    path_params: &'run BTreeSet<String>,
    trace_headers: &'run IndexMap<String, String>,
) -> RequestState<'run> {
    RequestState {
        route: CHAT_ROUTE,
        method: Some("POST"),
        headers: None,
        query: None,
        endpoint_marker: None,
        path_params,
        team_id: None,
        body,
        token,
        team: check.team.as_ref(),
        team_cached: None,
        project: None,
        user: None,
        user_budget: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: check.skip_budget_checks,
        settings: CommonSettings::default(),
        pricing_settings: PricingSettings::default(),
        trace_headers,
    }
}
