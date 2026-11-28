use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::agent_registry::AgentRegistry;
use crate::auth_key_budgets::money::Money;
use crate::auth_model_grants::access_source::AgentAccessSource;
use crate::auth_model_patterns::decision::ModelAccessContext;
use crate::auth_model_patterns::grant::key_model_aliases;
use crate::auth_policy_support::extract::ToolNameExtractors;
use crate::auth_prefetch::rows::CachedProject;
use crate::auth_pricing::catalog::PricingCatalog;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::RequestModelResolver;
use crate::auth_route_policy::admission::{RoutePolicyInput, is_api_route_allowed};
use crate::auth_team_lookup::lookup::TeamLookup;
use crate::auth_tenant_budgets::{TenantAdmission, TenantSources};
use crate::model_grant_intersection::sources::{GrantSources, ServingGroups};
use crate::organization_route_policy::team_context::TeamOrganizationLookup;
use crate::pass_through_registry::PassThroughRegistry;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::team_budget_admission::TeamAdmission;

use super::error::CommonChecksError;

// the user row fields the personal budget check reads, kept apart so a nonfinite ceiling can reach the comparison
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserBudget {
    pub user_id: String,
    pub user_email: Option<String>,
    pub max_budget: Money,
    pub spend: Decimal,
}

impl UserBudget {
    // rows store a Decimal optional ceiling, so only the finite shape arrives from the database
    #[must_use]
    pub fn from_row(row: &LiteLLMUserTable) -> Option<Self> {
        Some(Self {
            user_id: row.user_id.clone(),
            user_email: row.user_email.clone(),
            max_budget: Money::Finite(row.max_budget?),
            spend: row.spend,
        })
    }
}

pub const USER_BUDGET_ALERT_TYPE: &str = "user_budget";
pub const USER_EVENT_GROUP: &str = "user";

// CallInfo's fields for the user scope: the spend, the ceiling, the user and the event group the alert belongs to
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserBudgetAlert {
    pub spend: Decimal,
    pub max_budget: Money,
    pub user_id: String,
    pub user_email: Option<String>,
    pub event_group: &'static str,
}

// B4025 delivers the alerts; the auth check only hands over the record
pub trait UserAlertSink: Send + Sync {
    fn schedule_user_budget(&self, alert: UserBudgetAlert);
}

// B1105's get_chain_id_from_headers, injected because the metadata reader lives in the server's request layer
pub trait TraceIdPort: Send + Sync {
    fn chain_id(&self, headers: &IndexMap<String, String>) -> Option<String>;
}

// B1106's pre-seed and key tag injection plus the tag read the tag budget check performs
pub trait RequestMetadataPort: Send + Sync {
    fn pre_seed_metadata(&self, body: &mut JsonObject, route: &str);

    fn apply_key_tags(&self, body: &mut JsonObject, key_metadata: &Payload);

    fn tags(&self, body: &JsonObject) -> Vec<String>;
}

// the key metadata the port merges, which the token keeps behind the crate's own view
#[must_use]
pub fn token_metadata(token: &UserAPIKeyAuth) -> &Payload {
    &token.view.token.metadata
}

// B739's end-user budget check, which needs a concrete spend reader the auth crate cannot name
#[async_trait]
pub trait EndUserBudgetPort: Send + Sync {
    async fn check_budget(
        &self,
        end_user: &LiteLLMEndUserTable,
        route: &str,
    ) -> Result<(), CommonChecksError>;
}

// _fetch_team_org_id catches HTTPException only; every other failure escapes the request
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TeamOrganizationFailure {
    #[error("the team lookup raised an HTTPException")]
    Http,
    #[error("{0}")]
    Other(String),
}

#[async_trait]
pub trait TeamOrganizationPort: Send + Sync {
    async fn team_organization_id(
        &self,
        team_id: &str,
    ) -> Result<Option<String>, TeamOrganizationFailure>;
}

// _is_api_route_allowed's inputs, with the body the enrichment produced for the route gate
pub struct RouteRequest<'request> {
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub user_id_query: Option<&'request str>,
    pub body: &'request JsonObject,
    pub token: Option<&'request UserAPIKeyAuth>,
    pub user: Option<&'request LiteLLMUserTable>,
    pub registry: &'request PassThroughRegistry,
    pub admin_only_routes: &'request [String],
    pub team_allowed_routes: &'request [String],
}

// the route fallback returns a bool the pinned caller never reads: the check enforces by raising
pub trait RouteGate: Send + Sync {
    fn check(&self, request: &RouteRequest<'_>) -> Result<bool, Box<ProxyException>>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DeploymentRouteGate;

impl RouteGate for DeploymentRouteGate {
    fn check(&self, request: &RouteRequest<'_>) -> Result<bool, Box<ProxyException>> {
        let input = RoutePolicyInput {
            route: request.route,
            method: request.method,
            user_id_query: request.user_id_query,
            body: request.body,
            token: request.token,
            user: request.user,
            registry: request.registry,
            admin_only_routes: request.admin_only_routes,
            team_allowed_routes: request.team_allowed_routes,
        };
        is_api_route_allowed(&input).map(|()| true)
    }
}

// B749's vector store permissions, whose body type is the database row projection
#[async_trait]
pub trait ResourceGrantPort: Send + Sync {
    async fn check_vector_stores(
        &self,
        body: &JsonObject,
        token: Option<&UserAPIKeyAuth>,
        team: Option<&LiteLLMTeamTable>,
    ) -> Result<(), CommonChecksError>;
}

// what the auth service resolved for the request before common_checks runs
pub struct RequestState<'request> {
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: Option<&'request JsonObject>,
    pub query: Option<&'request JsonObject>,
    pub endpoint_marker: Option<bool>,
    pub path_params: &'request BTreeSet<String>,
    pub team_id: Option<&'request str>,
    pub body: &'request mut JsonObject,
    pub token: Option<&'request mut UserAPIKeyAuth>,
    pub team: Option<&'request LiteLLMTeamTable>,
    pub team_cached: Option<&'request LiteLLMTeamTableCachedObj>,
    pub project: Option<&'request CachedProject>,
    pub user: Option<&'request LiteLLMUserTable>,
    pub user_budget: Option<UserBudget>,
    pub end_user: Option<&'request LiteLLMEndUserTable>,
    pub global_spend: Option<Decimal>,
    pub skip_budget_checks: bool,
    pub settings: CommonSettings,
    pub pricing_settings: PricingSettings,
    pub trace_headers: &'request IndexMap<String, String>,
}

// the collaborators the proxy wires; an absent one means the gateway cannot perform that read
pub struct Collaborators<'deps> {
    pub resolver: &'deps RequestModelResolver,
    pub pricing: Option<&'deps dyn PricingCatalog>,
    pub team_lookup: Option<&'deps TeamLookup>,
    pub models: &'deps ModelAccessContext<'deps>,
    pub teams: &'deps TeamAdmission<'deps>,
    pub tenant_sources: &'deps TenantSources<'deps>,
    pub tenant: &'deps TenantAdmission<'deps>,
    pub grants: Option<&'deps dyn GrantSources>,
    pub serving: Option<&'deps dyn ServingGroups>,
    pub metadata: &'deps dyn RequestMetadataPort,
    pub trace: &'deps dyn TraceIdPort,
    pub user_alerts: Option<&'deps dyn UserAlertSink>,
    pub end_user_budget: Option<&'deps dyn EndUserBudgetPort>,
    pub registry: &'deps AgentRegistry,
    pub agent_access: Option<&'deps dyn AgentAccessSource>,
    pub route_gate: &'deps dyn RouteGate,
    pub route_registry: &'deps PassThroughRegistry,
    pub admin_only_routes: &'deps [String],
    pub team_allowed_routes: &'deps [String],
    pub user_id_query: Option<&'deps str>,
    pub team_org: Option<&'deps dyn TeamOrganizationPort>,
    pub route_template: Option<&'deps str>,
    pub resources: Option<&'deps dyn ResourceGrantPort>,
    pub tools: Option<&'deps ToolNameExtractors>,
}

// Python's bool(_model): a missing or empty request names no model
#[must_use]
pub fn models_truthy(models: &RequestedModels) -> bool {
    match models {
        RequestedModels::None => false,
        RequestedModels::One(name) => !name.is_empty(),
        RequestedModels::Many(names) => !names.is_empty(),
    }
}

// the key's team alias map, strings only as B747 reads it
#[must_use]
pub fn team_aliases(token: Option<&UserAPIKeyAuth>) -> BTreeMap<String, String> {
    token
        .and_then(|row| row.view.team_model_aliases.as_ref())
        .map(|payload| key_model_aliases(&payload.0))
        .unwrap_or_default()
}

// key_model_aliases_for_auth_check
#[must_use]
pub fn key_aliases(token: Option<&UserAPIKeyAuth>) -> BTreeMap<String, String> {
    token
        .map(|row| key_model_aliases(&row.view.token.aliases.0))
        .unwrap_or_default()
}

// B737's loader raised an HTTPException, which _fetch_team_org_id turns into a missing organization
pub struct CatchingTeamOrganization<'port> {
    pub port: &'port dyn TeamOrganizationPort,
}

#[derive(Debug, Error)]
#[error("{0}")]
pub struct TeamOrganizationOtherFailure(pub String);

#[async_trait]
impl TeamOrganizationLookup for CatchingTeamOrganization<'_> {
    type Failure = TeamOrganizationOtherFailure;

    async fn team_organization_id(&self, team_id: &str) -> Result<Option<String>, Self::Failure> {
        match self.port.team_organization_id(team_id).await {
            Ok(organization_id) => Ok(organization_id),
            Err(TeamOrganizationFailure::Http) => Ok(None),
            Err(TeamOrganizationFailure::Other(message)) => {
                Err(TeamOrganizationOtherFailure(message))
            }
        }
    }
}
