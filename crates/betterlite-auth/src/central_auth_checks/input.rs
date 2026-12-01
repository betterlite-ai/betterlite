use async_trait::async_trait;
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use rust_decimal::Decimal;

use crate::auth_end_users::defaults::key_end_user_budget_id;
use crate::auth_org_lookup::organization::OrgLookup;
use crate::auth_prefetch::rows::CachedProject;
use crate::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::spend_counter_batch::scope::SpendCounterScope;

use super::error::CentralChecksError;
use super::fetch::CentralFetches;

// get_end_user_object's inputs; the key's default budget id and end-user ceiling ride along
#[derive(Clone, Copy, Debug)]
pub struct EndUserFetch<'request> {
    pub end_user_id: &'request str,
    pub token_end_user_max_budget: Option<Decimal>,
    pub key_end_user_budget_id: Option<&'request str>,
}

// get_user_object(user_id_upsert=False): the upsert switch this module always passes off
#[derive(Clone, Copy, Debug)]
pub struct UserFetch<'request> {
    pub user_id: &'request str,
    pub upsert: bool,
}

// The request facts `_run_centralized_common_checks` reads besides the resolved token.
pub struct CentralChecksInput<'request> {
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: &'request HeaderMap,
    pub query: &'request JsonObject,
    pub request_data: &'request mut JsonObject,
    pub token: &'request mut UserAPIKeyAuth,
    pub force_virtual_key_checks: bool,
    pub settings: &'request Settings,
    pub database: bool,
    pub custom_auth_configured: bool,
    pub no_auth_dev_mode: bool,
    pub additional_public_route: bool,
}

pub struct CommonChecksRequest<'request> {
    pub route: &'request str,
    pub method: Option<&'request str>,
    pub headers: &'request HeaderMap,
    pub query: &'request JsonObject,
    pub body: &'request mut JsonObject,
    pub token: UserAPIKeyAuth,
    pub team: Option<&'request LiteLLMTeamTable>,
    pub team_cached: Option<&'request LiteLLMTeamTableCachedObj>,
    pub user: Option<&'request LiteLLMUserTable>,
    pub project: Option<&'request CachedProject>,
    pub end_user: Option<&'request LiteLLMEndUserTable>,
    pub global_spend: Option<Decimal>,
    pub skip_budget_checks: bool,
}

pub struct TeamModelBudgetRequest<'request> {
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub token: &'request UserAPIKeyAuth,
}

pub struct ReservationRequest<'request> {
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub token: UserAPIKeyAuth,
    pub team: Option<&'request LiteLLMTeamTable>,
    pub user: Option<&'request LiteLLMUserTable>,
    pub end_user_id: Option<&'request str>,
    pub end_user: Option<&'request LiteLLMEndUserTable>,
    pub skip_budget_checks: bool,
}

// B754's common_checks, B753's team-model budget and B1225's reservation, in that order inside the try block.
#[async_trait]
pub trait CentralPolicyChecks: Send + Sync {
    async fn common_checks(
        &self,
        request: CommonChecksRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError>;

    async fn team_model_budget(
        &self,
        request: TeamModelBudgetRequest<'_>,
    ) -> Result<(), CentralChecksError>;

    async fn reservation(
        &self,
        request: ReservationRequest<'_>,
    ) -> Result<UserAPIKeyAuth, CentralChecksError>;
}

pub struct SkipRequest<'request> {
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub token: &'request UserAPIKeyAuth,
}

// B1225's free-model bypass: only a named model the router prices at zero skips the budget checks.
pub trait SkipBudgetChecks: Send + Sync {
    fn skip(&self, request: &SkipRequest<'_>) -> Result<bool, CentralChecksError>;
}

// B1106's pre-seed and the client tag merge, in that order, before common_checks reads the body.
pub trait PreAuthMetadata: Send + Sync {
    fn pre_seed(&self, body: &mut JsonObject, route: &str);

    fn apply_header_tags(&self, body: &mut JsonObject, headers: &HeaderMap);
}

// B2316's admission counter bind and the release the finally block always performs.
pub trait CounterBatch: Send + Sync {
    fn bind(&self, token: &UserAPIKeyAuth, end_user_id: Option<&str>);

    fn release(&self);
}

impl CounterBatch for SpendCounterScope {
    fn bind(&self, token: &UserAPIKeyAuth, end_user_id: Option<&str>) {
        self.bind_admission_counter_keys(token, end_user_id);
    }

    fn release(&self) {
        self.release_spend_counter_batch();
    }
}

// B880's extraction and validation of the request's end-user id, with B739's key budget id.
#[async_trait]
pub trait EndUserIdResolution: Send + Sync {
    fn raw_id(&self, body: &JsonObject, headers: &HeaderMap) -> Option<String>;

    async fn resolve(
        &self,
        raw: Option<&str>,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError>;
}

pub struct CentralChecksDeps<'deps> {
    pub fetches: &'deps dyn CentralFetches,
    pub end_users: &'deps dyn EndUserIdResolution,
    pub org: &'deps OrgLookup,
    pub outage: &'deps AllowRequestsOnOutage,
    pub default_budget: &'deps dyn KeyDefaultBudgetSource,
    pub policy: &'deps dyn CentralPolicyChecks,
    pub metadata: &'deps dyn PreAuthMetadata,
    pub counters: &'deps dyn CounterBatch,
    pub skip: &'deps dyn SkipBudgetChecks,
}

// B739's key_end_user_budget_id over the token's metadata
#[must_use]
pub fn token_key_end_user_budget_id(token: &UserAPIKeyAuth) -> Option<String> {
    key_end_user_budget_id(Some(&token.view.token.metadata)).map(str::to_owned)
}
