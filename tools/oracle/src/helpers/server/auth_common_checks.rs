use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_common_checks::context::{
    Collaborators, DeploymentRouteGate, RequestState,
};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_common_checks::run_common_checks;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::catalog::{
    CoreDecoders, EmptyCatalog, RequestModelResolver,
};
use betterlite_auth::auth_tenant_budgets::{TenantAdmission, TenantSources};
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use chrono::Utc;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Runtime};

#[path = "auth_common_checks/doubles.rs"]
mod doubles;

use doubles::Environment;

const CHAT_ROUTE: &str = "/v1/chat/completions";

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

static EMPTY_ROUTES: PassThroughRegistry = PassThroughRegistry {
    root_path: String::new(),
    registrations: Vec::new(),
};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    checks: Vec<Check>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Check {
    scenario: String,
    model: String,
    #[serde(default)]
    team: Option<LiteLLMTeamTable>,
    #[serde(default)]
    token: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    membership: Option<LiteLLMTeamMembership>,
    #[serde(default)]
    access_group: Option<AccessGroupTable>,
    #[serde(default)]
    agent: Option<AgentResponse>,
    #[serde(default)]
    skip_budget_checks: bool,
}

#[derive(Debug, Serialize)]
struct CheckView {
    scenario: String,
    allowed: bool,
    error: Option<DenialView>,
}

#[derive(Debug, Serialize)]
struct DenialView {
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let views: Vec<CheckView> = input
            .checks
            .iter()
            .map(|check| answer(check, &runtime))
            .collect();
        serde_json::to_value(views).or_value_error()
    }
}

fn answer(check: &Check, runtime: &Runtime) -> CheckView {
    match runtime.block_on(run_check(check)) {
        Ok(()) => view(check, None),
        Err(error) => view(check, Some(&error)),
    }
}

fn view(check: &Check, error: Option<&CommonChecksError>) -> CheckView {
    let denial = error.and_then(denial);
    CheckView {
        scenario: check.scenario.clone(),
        allowed: denial.is_none() && error.is_none(),
        error: denial,
    }
}

// the blocked team raises an ordinary exception, which this component does not envelope
fn denial(error: &CommonChecksError) -> Option<DenialView> {
    match error {
        CommonChecksError::Failure(AuthFailure::Other { .. }) => None,
        CommonChecksError::Failure(failure) => {
            Some(denial_of(as_proxy_exception(failure).exception()))
        }
        CommonChecksError::Proxy(exception) => Some(denial_of(exception)),
        CommonChecksError::Spend(_) => None,
    }
}

fn denial_of(exception: &ProxyException) -> DenialView {
    DenialView {
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
    }
}

async fn run_check(check: &Check) -> Result<(), CommonChecksError> {
    let environment = Arc::new(Environment {
        membership: check.membership.clone(),
        access_group: check.access_group.clone(),
    });
    let lookup = doubles::lookup(&environment);
    let mut token = check
        .token
        .clone()
        .map(|fields| UserAPIKeyAuth::construct(AuthInput::Dict(fields)))
        .transpose()
        .map_err(|error| CommonChecksError::other(error.to_string()))?;
    let registry = AgentRegistry::default();
    if let Some(agent) = &check.agent {
        registry.register_agent(agent.clone());
    }
    let mut body = JsonObject::new();
    body.insert("model".to_owned(), Json::Text(check.model.clone()));
    let resolver = RequestModelResolver {
        catalog: Arc::new(EmptyCatalog),
        decoders: Arc::new(CoreDecoders),
    };
    let aliases = BTreeMap::new();
    let models = ModelAccessContext {
        view: None,
        global_model_aliases: &aliases,
        compaction: None,
        provider: &UNRESOLVED,
        max_recurse_depth: 5,
    };
    let teams = TeamAdmission {
        reader: environment.as_ref(),
        memberships: environment.as_ref(),
        defaults: environment.as_ref(),
        member_alerts: None,
        team_alerts: None,
        durations: environment.as_ref(),
        models: &models,
        now: Utc::now(),
    };
    let tenant = TenantAdmission {
        reader: environment.as_ref(),
        alerts: None,
    };
    let sources = TenantSources {
        database: false,
        organizations: None,
        cache: None,
        tags: None,
        groups: None,
    };
    let path_params = BTreeSet::new();
    let trace_headers = IndexMap::new();
    let route_gate = DeploymentRouteGate;
    let mut request = RequestState {
        route: CHAT_ROUTE,
        method: Some("POST"),
        headers: None,
        query: None,
        endpoint_marker: None,
        path_params: &path_params,
        team_id: None,
        body: &mut body,
        token: token.as_mut(),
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
        trace_headers: &trace_headers,
    };
    let deps = Collaborators {
        resolver: &resolver,
        pricing: None,
        team_lookup: Some(&lookup),
        models: &models,
        teams: &teams,
        tenant_sources: &sources,
        tenant: &tenant,
        grants: None,
        serving: Some(environment.as_ref()),
        metadata: environment.as_ref(),
        trace: environment.as_ref(),
        user_alerts: None,
        end_user_budget: None,
        registry: &registry,
        agent_access: Some(environment.as_ref()),
        route_gate: &route_gate,
        route_registry: &EMPTY_ROUTES,
        admin_only_routes: &[],
        team_allowed_routes: &[],
        user_id_query: None,
        team_org: Some(environment.as_ref()),
        route_template: None,
        resources: Some(environment.as_ref()),
        tools: None,
    };
    run_common_checks(&mut request, &deps)
        .await
        .map(|_passed| ())
}
