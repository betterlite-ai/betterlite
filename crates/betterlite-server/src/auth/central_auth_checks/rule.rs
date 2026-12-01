use std::fmt;
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::central_auth_checks::input::{
    CentralPolicyChecks, CounterBatch, EndUserIdResolution, PreAuthMetadata, SkipBudgetChecks,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_db::database_availability::policy::AllowRequestsOnOutage;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;

use crate::auth::auth_identity::AuthContext;

// clippy's struct_excessive_bools allows two bools per struct, and these switches are independent
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CentralSwitch(pub bool);

// What the composition resolved before the checks run: the caller, the switches only it can know and
// every collaborator the pipeline calls. B052 inserts it; without one the stage is inert.
pub struct CentralAuthChecksRule {
    pub auth: UserAPIKeyAuth,
    pub force_virtual_key_checks: CentralSwitch,
    pub custom_auth_configured: CentralSwitch,
    pub no_auth_dev_mode: CentralSwitch,
    pub additional_public_route: CentralSwitch,
    pub fetches: Arc<dyn CentralFetches>,
    pub end_users: Arc<dyn EndUserIdResolution>,
    pub org: Arc<OrgLookup>,
    pub outage: AllowRequestsOnOutage,
    pub default_budget: Arc<dyn KeyDefaultBudgetSource>,
    pub policy: Arc<dyn CentralPolicyChecks>,
    pub metadata: Arc<dyn PreAuthMetadata>,
    pub counters: Arc<dyn CounterBatch>,
    pub skip: Arc<dyn SkipBudgetChecks>,
    pub applied: Mutex<Option<UserAPIKeyAuth>>,
}

// the token never reaches the debug line, only the switches the rule carries
impl fmt::Debug for CentralAuthChecksRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CentralAuthChecksRule")
            .field("force_virtual_key_checks", &self.force_virtual_key_checks.0)
            .field("custom_auth_configured", &self.custom_auth_configured.0)
            .field("no_auth_dev_mode", &self.no_auth_dev_mode.0)
            .field("additional_public_route", &self.additional_public_route.0)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct CentralAuthChecksStageInput {
    pub context: AuthContext,
    pub rule: Option<Arc<CentralAuthChecksRule>>,
    pub route: String,
    pub method: Option<String>,
    pub headers: HeaderMap,
    pub query: JsonObject,
    pub body: JsonObject,
    pub settings: Settings,
    pub database: bool,
}
