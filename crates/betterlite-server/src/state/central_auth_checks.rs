use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::central_auth_checks::input::{
    CounterBatch, EndUserIdResolution, PreAuthMetadata,
};
use betterlite_auth::team_budget_admission::sources::MembershipSource;
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use self::build::build;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod alerts;
mod build;
mod default_budget;
mod end_users;
mod fetches;
mod tests;

// every shared collaborator _run_centralized_common_checks reads, built once from the config and the store
pub struct CentralPorts {
    pub fetches: Arc<dyn CentralFetches>,
    pub org: Arc<OrgLookup>,
    pub team_lookup: Arc<TeamLookup>,
    pub end_users: Arc<dyn EndUserIdResolution>,
    pub default_budget: Arc<dyn KeyDefaultBudgetSource>,
    pub metadata: Arc<dyn PreAuthMetadata>,
    pub counters: Arc<dyn CounterBatch>,
    // the member rows common_checks and the key model check read; absent without a store, as the stage's Unconfigured source is
    pub memberships: Option<Arc<dyn MembershipSource>>,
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
