use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::central_auth_checks::input::{
    CounterBatch, EndUserIdResolution, PreAuthMetadata,
};
use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use self::build::build;
use crate::app::spend::cli_writer_store;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::state::ServerState;
use crate::state::auth_resource_grants;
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
}

enum Installed {
    Unbuilt,
    Failed,
    Ready(Arc<CentralPorts>),
}

pub struct Slot {
    pub settings: Arc<Settings>,
    pub database: bool,
    installed: Mutex<Installed>,
    // budget_alerts' alerting proxy; the composition sets it once, and while it is empty the sink sends nothing
    alerts: Arc<Mutex<Option<Arc<ProxyAlerts>>>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            settings: Arc::new(config.sections.central_auth_checks.clone()),
            database: auth_resource_grants::Slot::new(config, shared).database,
            installed: Mutex::new(Installed::Unbuilt),
            alerts: Arc::new(Mutex::new(None)),
        }
    }

    // the alerting proxy the global-spend sink forwards to; the proxy composition that owns it calls this once
    pub fn set_alerts(&self, alerts: Arc<ProxyAlerts>) {
        *self.alerts.lock().unwrap_or_else(PoisonError::into_inner) = Some(alerts);
    }

    // the first request that needs the ports builds them once; a failed build refuses instead of skipping admission
    #[must_use]
    pub fn ports(
        &self,
        state: &Arc<ServerState>,
        tasks: &TaskTracker,
    ) -> Option<Arc<CentralPorts>> {
        self.install(state, cli_writer_store(state).as_ref(), tasks)
    }

    // the builder takes the store as an argument so a test never reads the process DATABASE_URL
    #[must_use]
    pub(crate) fn install(
        &self,
        state: &Arc<ServerState>,
        store: Option<&Arc<PostgresStore>>,
        tasks: &TaskTracker,
    ) -> Option<Arc<CentralPorts>> {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(&*installed, Installed::Unbuilt) {
            *installed = build(state, self, store, tasks)
                .map_or(Installed::Failed, |ports| Installed::Ready(Arc::new(ports)));
        }
        match &*installed {
            Installed::Ready(ports) => Some(Arc::clone(ports)),
            Installed::Failed | Installed::Unbuilt => None,
        }
    }
}
