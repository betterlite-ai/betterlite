use crate::auth::auth_model_patterns::ModelPatternRule;
use crate::state::jwt_provisioning::Services as ProvisioningServices;
use crate::state::shared::Shared;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::jwt_team_authorization::managed::ManagedAgentTeam;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as Policy;
use betterlite_config::types::Config;
use std::fmt;
use std::sync::{Arc, Mutex};

pub struct Services {
    pub lookup: Arc<TeamLookup>,
    pub memberships: Arc<MembershipLookup>,
    pub registry: PassThroughRegistry,
    pub identity: Arc<ProvisioningServices>,
    pub models: Arc<ModelPatternRule>,
    pub managed: Arc<dyn ManagedAgentTeam>,
}
impl fmt::Debug for Services {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JWT authorization services")
    }
}
pub struct Slot {
    pub settings: Settings,
    pub policy: Policy,
    pub max_recurse_depth: i64,
    pub services: Mutex<Option<Arc<Services>>>,
}
impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: config.sections.jwt_settings.clone(),
            policy: config.sections.jwt_team_authorization,
            max_recurse_depth: config.sections.database_reencryption.max_recurse_depth,
            services: Mutex::new(None),
        }
    }
}
