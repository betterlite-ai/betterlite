use std::fmt;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use arc_swap::ArcSwapOption;
use betterlite_router::budget_windows::budget::DeploymentLimits;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_value_store::Clock;
use chrono::DateTime;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use super::Installed;
use super::later::install_later;
use super::limits::spec_limits;
use crate::routing::budget_windows::PeriodParser;
use crate::state::ServerState;

// The router's RouterBudgetLimiting: empty until startup installs it or the first budgeted deployment starts it
#[derive(Default)]
pub struct Slot {
    // each selection, logger and provider read loads this per call, so a limiter started later is seen at once
    pub(crate) current: ArcSwapOption<Installed>,
    pub(crate) later: Mutex<Later>,
}

#[derive(Default)]
pub(crate) struct Later {
    pub(crate) context: Option<Arc<Context>>,
    // Some while an install runs: the newest edit per deployment id, applied before the runtime is stored
    pub(crate) queued: Option<IndexMap<String, Edit>>,
}

// What routing_budgets::install records at startup, even when it installs nothing
pub(crate) struct Context {
    pub(crate) owner: Weak<ServerState>,
    pub(crate) tasks: TaskTracker,
    pub(crate) clock: Clock,
    // the executor's clock and the time zone database the startup parse read, for every later budget_duration
    pub(crate) wall: fn() -> u64,
    pub(crate) database: TimeZoneDatabase,
}

pub(crate) enum Edit {
    Sync(DeploymentLimits),
    Release,
}

impl fmt::Debug for Slot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Slot")
            .field("installed", &self.current.load().is_some())
            .finish_non_exhaustive()
    }
}

impl Context {
    // duration_in_seconds reads a month's length at the moment the deployment arrives
    pub(crate) fn parser(&self) -> PeriodParser<'_> {
        let now = i64::try_from((self.wall)())
            .ok()
            .and_then(DateTime::from_timestamp_secs)
            .unwrap_or(DateTime::UNIX_EPOCH);
        PeriodParser {
            now,
            timezone: None,
            database: &self.database,
        }
    }
}

impl Slot {
    // Router._sync_deployment_budget_config: it runs under the router's registry lock, so starting a limiter is one spawn
    pub fn registered(&self, spec: &DeploymentSpec) {
        let Some(model_id) = spec.id() else {
            return;
        };
        let mut later = self.later.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(context) = later.context.clone() else {
            tracing::debug!(
                model_id,
                "the server has not started; the deployment budget waits"
            );
            return;
        };
        let limits = spec_limits(spec, context.parser());
        if let Some(installed) = self.current.load_full() {
            drop(later);
            installed.runtime.sync_deployment(&limits);
            return;
        }
        if let Some(queued) = &mut later.queued {
            queued.insert(model_id.to_owned(), Edit::Sync(limits));
            return;
        }
        // should_init_router_budget_limiter is looser, but the deployment this call adds needs all three
        if limits.max_budget.is_none() || limits.period.is_none() {
            return;
        }
        later.queued = Some(IndexMap::from([(model_id.to_owned(), Edit::Sync(limits))]));
        drop(later);
        let _install = context.tasks.spawn(install_later(Arc::clone(&context)));
    }

    // Router.delete_deployment: the window goes, and an install that is still running drops it too
    pub fn released(&self, model_id: &str) {
        let mut later = self.later.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(queued) = &mut later.queued {
            queued.insert(model_id.to_owned(), Edit::Release);
            return;
        }
        drop(later);
        if let Some(installed) = self.current.load_full() {
            installed.runtime.unregister_deployment(model_id);
        }
    }
}
