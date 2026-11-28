use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_common_checks::context::{
    EndUserBudgetPort, ResourceGrantPort, TeamOrganizationPort, UserAlertSink,
};
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_auth::auth_model_patterns::pattern::ProviderInference;
use betterlite_auth::auth_model_patterns::view::ModelAccessView;
use betterlite_auth::auth_policy_support::extract::ToolNameExtractors;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_request_models::catalog::RequestModelResolver;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::Settings as PricingSettings;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::team_budget_admission::TeamBudgetRule;

// what the auth service resolved before common_checks runs: the caller's rows and the collaborators each check reads
pub struct CommonChecksRule {
    pub auth: Option<UserAPIKeyAuth>,
    pub team: Option<LiteLLMTeamTable>,
    pub team_cached: Option<LiteLLMTeamTableCachedObj>,
    pub project: Option<CachedProject>,
    pub user: Option<LiteLLMUserTable>,
    pub end_user: Option<LiteLLMEndUserTable>,
    pub global_spend: Option<Decimal>,
    pub skip_budget_checks: bool,
    pub catalog: Option<Arc<dyn PricingCatalog>>,
    pub view: Option<Arc<dyn ModelAccessView>>,
    pub provider: Option<Arc<dyn ProviderInference>>,
    pub global_model_aliases: BTreeMap<String, String>,
    pub team_lookup: Option<Arc<TeamLookup>>,
    pub teams: Arc<TeamBudgetRule>,
    pub tenant: Arc<TenantBudgetRule>,
    pub grant: Arc<GrantRule>,
    pub agent_access: Option<Arc<dyn AgentAccessSource>>,
    pub user_alerts: Option<Arc<dyn UserAlertSink>>,
    pub end_user_budget: Option<Arc<dyn EndUserBudgetPort>>,
    pub team_org: Option<Arc<dyn TeamOrganizationPort>>,
    pub resources: Option<Arc<dyn ResourceGrantPort>>,
    pub registry: Arc<AgentRegistry>,
}

impl Default for CommonChecksRule {
    fn default() -> Self {
        Self {
            auth: None,
            team: None,
            team_cached: None,
            project: None,
            user: None,
            end_user: None,
            global_spend: None,
            skip_budget_checks: false,
            catalog: None,
            view: None,
            provider: None,
            global_model_aliases: BTreeMap::new(),
            team_lookup: None,
            teams: Arc::new(TeamBudgetRule::default()),
            tenant: Arc::new(TenantBudgetRule::default()),
            grant: Arc::new(GrantRule::default()),
            agent_access: None,
            user_alerts: None,
            end_user_budget: None,
            team_org: None,
            resources: None,
            registry: Arc::new(AgentRegistry::default()),
        }
    }
}

// the token never reaches the debug line, only which rows the rule carries
impl fmt::Debug for CommonChecksRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommonChecksRule")
            .field("has_auth", &self.auth.is_some())
            .field("has_team", &self.team.is_some())
            .field("has_project", &self.project.is_some())
            .field("has_user", &self.user.is_some())
            .field("has_end_user", &self.end_user.is_some())
            .field("global_spend", &self.global_spend)
            .field("skip_budget_checks", &self.skip_budget_checks)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct CommonChecksStageInput {
    pub context: AuthContext,
    pub rule: Option<Arc<CommonChecksRule>>,
    pub route: String,
    pub method: Option<String>,
    pub body: JsonObject,
    pub headers: JsonObject,
    pub query: JsonObject,
    pub trace_headers: IndexMap<String, String>,
    pub path_params: BTreeSet<String>,
    pub team_id: Option<String>,
    pub settings: CommonSettings,
    pub pricing_settings: PricingSettings,
    pub resolver: Arc<RequestModelResolver>,
    pub max_recurse_depth: i64,
    pub database: bool,
    pub route_template: Option<String>,
    pub tools: Option<Arc<ToolNameExtractors>>,
    pub admin_only_routes: Vec<String>,
    pub team_allowed_routes: Vec<String>,
    pub route_registry: PassThroughRegistry,
    pub user_id_query: Option<String>,
}
