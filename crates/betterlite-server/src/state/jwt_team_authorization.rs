use crate::app::agents::auth_ports::team::ResolverAgentTeam;
use crate::app::agents::services::AgentServices;
use crate::auth::auth_model_patterns::ModelPatternRule;
use crate::state::ServerState;
use crate::state::jwt_provisioning::Services as ProvisioningServices;
use crate::state::jwt_provisioning::build::Built;
use crate::state::shared::Shared;
use betterlite_auth::auth_model_patterns::grant::ModelGrantPattern;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::jwt_team_authorization::managed::ManagedAgentTeam;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as Policy;
use betterlite_config::types::Config;
use betterlite_error::proxy_error_types::ModelAccessObject;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

pub struct Services {
    pub lookup: Arc<TeamLookup>,
    pub memberships: Arc<MembershipLookup>,
    pub registry: PassThroughRegistry,
    pub identity: Arc<ProvisioningServices>,
    pub models: Arc<ModelPatternRule>,
    pub managed: Arc<dyn ManagedAgentTeam>,
}
impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JWT authorization services")
    }
}
pub struct Slot {
    pub agents: AgentServices,
    pub settings: Settings,
    pub policy: Policy,
    pub max_recurse_depth: i64,
    pub services: Mutex<Option<Arc<Services>>>,
}
pub(crate) mod backend;

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            agents: AgentServices::new(config, shared),
            settings: config.sections.jwt_settings.clone(),
            policy: config.sections.jwt_team_authorization,
            max_recurse_depth: config.sections.database_reencryption.max_recurse_depth,
            services: Mutex::new(None),
        }
    }

    pub(crate) fn compose(
        &self,
        state: &Arc<ServerState>,
        built: &Built,
    ) -> Arc<backend::TeamBackend> {
        let services = {
            let mut installed = self.services.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(installed.get_or_insert_with(|| {
                Arc::new(Services {
                    lookup: Arc::clone(&built.teams),
                    memberships: Arc::clone(&built.memberships),
                    registry: state.virtual_key_routes.registry_snapshot(),
                    identity: Arc::clone(&built.services),
                    models: Arc::new(ModelPatternRule {
                        view: Some(Arc::clone(&built.central.collaborators.view)),
                        provider: Some(Arc::clone(&built.central.collaborators.provider)),
                        global_model_aliases: built
                            .central
                            .collaborators
                            .global_model_aliases
                            .clone(),
                        object: ModelAccessObject::Team,
                        grant: ModelGrantPattern::default(),
                    }),
                    managed: match self
                        .agents
                        .delegated_access(&built.central, self.max_recurse_depth)
                    {
                        Some(resolver) => Arc::new(ResolverAgentTeam { resolver }),
                        None => Arc::new(backend::MissingManagedTeam),
                    },
                })
            }))
        };
        Arc::new(backend::TeamBackend {
            services,
            settings: self.settings.clone(),
            policy: self.policy,
            max_recurse_depth: self.max_recurse_depth,
        })
    }
}
