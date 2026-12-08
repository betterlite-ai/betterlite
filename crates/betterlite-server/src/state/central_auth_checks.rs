use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::central_auth_checks::input::{
    CounterBatch, EndUserIdResolution, PreAuthMetadata,
};
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use self::build::{GatewayCache, build, tracker};
use self::collaborators::CheckCollaborators;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::budget_services::BudgetServices;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::router_views::RouterViews;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod alerts;
mod budget_rows;
pub(crate) mod build;
pub mod collaborators;
mod default_budget;
mod end_users;
pub(crate) mod fetches;
mod grants;
mod model_access;
mod pricing;
mod read_context;
mod resources;
mod spend;
mod tests;

pub struct CentralPorts {
    pub fetches: Arc<dyn CentralFetches>,
    pub org: Arc<OrgLookup>,
    pub team_lookup: Arc<TeamLookup>,
    pub end_users: Arc<dyn EndUserIdResolution>,
    pub default_budget: Arc<dyn KeyDefaultBudgetSource>,
    pub metadata: Arc<dyn PreAuthMetadata>,
    pub counters: Arc<dyn CounterBatch>,
    // the rule common_checks and the key model check carry, over the member rows source; without a store its memberships stay unset
    pub member_checks: Arc<TeamBudgetRule>,
    // every request-independent collaborator common_checks reads, built once over the shared rows and caches
    pub collaborators: Arc<CheckCollaborators>,
}

#[derive(Default)]
enum Installed {
    #[default]
    Unbuilt,
    Failed,
    Ready(Arc<CentralPorts>),
}

// The ports' lazy build state, kept off the central Slot: B8621's MCP fixture builds a Slot from its settings alone.
#[derive(Default)]
pub(crate) struct PortsInstall {
    installed: Mutex<Installed>,
    // budget_alerts' alerting proxy; the composition writes it once here, and while it is empty the sink sends nothing
    pub(crate) alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
    // B8611's router views; read on every call, and while it is empty the router-side checks answer as llm_router None
    pub(crate) router: Arc<Mutex<Option<Arc<RouterViews>>>>,
    // B8481's shared budget services; read on every call, and while it is empty a spend that must be read is refused
    pub(crate) budget: Arc<Mutex<Option<Arc<BudgetServices>>>>,
}

impl PortsInstall {
    // the store is resolved only inside the one-time build, since cli_writer_store opens a new pool on every call
    pub(crate) fn install<Store>(
        &self,
        state: &Arc<ServerState>,
        store: Store,
        tasks: &TaskTracker,
    ) -> Option<Arc<CentralPorts>>
    where
        Store: FnOnce() -> Option<Arc<PostgresStore>>,
    {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            let resolved = store();
            *installed = build(state, self, resolved.as_ref(), tasks)
                .map_or(Installed::Failed, |ports| Installed::Ready(Arc::new(ports)));
        }
        match &*installed {
            Installed::Ready(ports) => Some(Arc::clone(ports)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }
}

// The org port's lookup, built beside the ports it feeds; it reads the same optional database as the team lookup.
fn org_lookup(
    state: &Arc<ServerState>,
    store: Option<&Arc<PostgresStore>>,
    cache: &Arc<GatewayCache>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<OrgLookup> {
    let org_cache: Arc<dyn OrgCache> = Arc::new(GatewayOrgCache {
        cache: Arc::clone(cache),
    });
    Arc::new(OrgLookup {
        store: store.map(|writer| -> Arc<dyn OrgStore> {
            Arc::new(DatabaseOrgStore {
                reader: writer.as_ref().clone(),
                writer: writer.as_ref().clone(),
                availability: Arc::new(Availability::default()),
                default_deadline_seconds: deadline_seconds,
                tracker: Arc::new(tracker()),
                tasks: tasks.clone(),
            })
        }),
        cache: org_cache,
        in_memory_ttl: state.config.sections.auth_org_lookup.in_memory_ttl,
    })
}

pub struct Slot {
    pub settings: Arc<Settings>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: Arc::new(config.sections.central_auth_checks.clone()),
        }
    }
}
