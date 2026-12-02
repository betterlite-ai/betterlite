use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::alerts::BudgetAlertSink;
use crate::auth_key_budgets::money::Money;
use crate::auth_key_budgets::spend::SpendReader;
use crate::auth_model_budgets::limits::UserModelBudgetLimiter;
use crate::auth_request_models::RequestedModels;
use crate::auth_user_lookup::lookup::UserLookup;
use crate::budget_primitives::window_start::DurationParser;
use crate::key_context::service::AuthServiceSink;
use crate::resolved_key::auth::UserAPIKeyAuth;

// everything validate_resolved_virtual_key reads from the proxy, each port the service B-level owner composed
pub struct Dependencies<'deps> {
    pub has_database: bool,
    pub has_router: bool,
    pub global_max_budget: Decimal,
    pub minimum_custom_key_length: i64,
    pub admin_name: &'deps str,
    pub global_alert_emails: Option<&'deps BTreeMap<String, JsonData>>,
    pub alert_fraction: Money,
    pub throttle_pct: Option<f64>,
    pub clock: &'deps dyn SuccessClock,
    pub durations: &'deps (dyn DurationParser + Sync),
    pub access: Option<&'deps dyn KeyAccessEnforcer>,
    pub prefetch: &'deps dyn ReferencedObjects,
    pub users: Option<&'deps UserLookup>,
    pub models: &'deps dyn RequestModels,
    pub zero_cost: &'deps dyn ZeroCostProbe,
    pub spend: &'deps dyn SpendReader,
    pub members: Option<&'deps dyn TeamMemberSource>,
    pub alerts: Option<&'deps dyn BudgetAlertSink>,
    pub user_model_budget: Option<&'deps dyn UserModelBudgetLimiter>,
    pub key_budget: Option<&'deps dyn KeyBudgetFallback>,
    pub end_user_model_budget: Option<&'deps dyn EndUserModelBudgetLimiter>,
    pub teams: Option<&'deps dyn TeamSource>,
    pub permissions: Option<&'deps dyn UnresolvableTeamPermissions>,
    pub projects: Option<&'deps dyn ProjectSource>,
    pub global_spend: Option<&'deps dyn GlobalSpendSource>,
    pub proxy_alerts: Option<&'deps dyn ProxyAlertSink>,
    pub service: &'deps dyn AuthServiceSink,
}

// _enforce_key_and_fallback_model_access: B889 owns the key and fallback model authorization
#[async_trait]
pub trait KeyAccessEnforcer: Send + Sync {
    async fn enforce(
        &self,
        token: &UserAPIKeyAuth,
        request_data: &mut JsonObject,
        route: &str,
    ) -> Result<(), AuthFailure>;
}

// _prefetch_referenced_auth_objects is best effort: B735 logs a failed fill and the request goes on
#[async_trait]
pub trait ReferencedObjects: Send + Sync {
    async fn prefetch(&self, token: &UserAPIKeyAuth, end_user_id: Option<&str>);
}

// team_membership_auth_cache_key plus TeamMembershipRepository.find_first(include=litellm_budget_table)
#[async_trait]
pub trait TeamMemberSource: Send + Sync {
    async fn cached(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, AuthFailure>;
    async fn find(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, AuthFailure>;
    // the source caches a returned row for exactly the ttl it is given
    async fn remember(
        &self,
        user_id: &str,
        team_id: &str,
        member: &LiteLLMTeamMembership,
        ttl: f64,
    ) -> Result<(), AuthFailure>;
}

pub struct TeamSnapshot {
    pub metadata: Option<Payload>,
    pub object_permission: Option<LiteLLMObjectPermissionTable>,
}

// get_team_object: an HTTPException is the only failure the source catches
pub enum TeamLookup {
    Found(Box<TeamSnapshot>),
    HttpFailure,
}

#[async_trait]
pub trait TeamSource: Send + Sync {
    async fn get(&self, team_id: &str) -> Result<TeamLookup, AuthFailure>;
}

// _resolve_object_permission_for_unresolvable_team: the fallback team still resolves its permission row
#[async_trait]
pub trait UnresolvableTeamPermissions: Send + Sync {
    async fn resolve(
        &self,
        object_permission_id: Option<&str>,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, AuthFailure>;
}

pub struct ProjectSnapshot {
    pub metadata: Option<Payload>,
    pub alias: Option<String>,
}

#[async_trait]
pub trait ProjectSource: Send + Sync {
    async fn get(&self, project_id: &str) -> Result<Option<ProjectSnapshot>, AuthFailure>;
}

// _get_model_from_request_context, with the router alias rules B881 owns
pub trait RequestModels: Send + Sync {
    fn model(
        &self,
        request_data: &JsonObject,
        route: &str,
        team_id: Option<&str>,
    ) -> Result<Option<RequestedModels>, Box<AuthFailure>>;
}

pub(super) fn model_from_request(
    deps: &Dependencies<'_>,
    request_data: &JsonObject,
    route: &str,
    token: &UserAPIKeyAuth,
) -> Result<Option<RequestedModels>, Box<AuthFailure>> {
    deps.models
        .model(request_data, route, token.view.token.team_id.as_deref())
}

// _is_model_cost_zero: false when the cost map or the router is absent
pub trait ZeroCostProbe: Send + Sync {
    fn is_zero(&self, model: &RequestedModels) -> bool;
}

// _check_key_model_budget_with_fallback: B753 enforces one model and may rewrite the request model
#[async_trait]
pub trait KeyBudgetFallback: Send + Sync {
    async fn check(
        &self,
        token: &UserAPIKeyAuth,
        model: &str,
        request_data: &mut JsonObject,
        route: &str,
    ) -> Result<(), AuthFailure>;
}

// the limiter port this stage defines; B8481 supplies it, and its boolean answer is ignored unless it raises
#[async_trait]
pub trait EndUserModelBudgetLimiter: Send + Sync {
    // ast-grep-ignore: no-long-names
    async fn is_end_user_within_model_budget(
        &self,
        end_user_id: &str,
        end_user_model_max_budget: &BTreeMap<String, JsonData>,
        model: &str,
    ) -> Result<bool, ErrorClass>;
}

// _fetch_global_spend_with_event_coordination, with B753's coordinator behind it
#[async_trait]
pub trait GlobalSpendSource: Send + Sync {
    async fn current_spend(&self) -> Result<Option<Decimal>, AuthFailure>;
}

// CallInfo(type="proxy_budget") carries the team as well as the key and admin
pub struct ProxyBudgetEvent {
    pub token: Option<SecretString>,
    pub spend: Decimal,
    pub max_budget: Decimal,
    pub user_id: String,
    pub team_id: Option<String>,
}

pub trait ProxyAlertSink: Send + Sync {
    fn schedule(&self, event: ProxyBudgetEvent);
}
