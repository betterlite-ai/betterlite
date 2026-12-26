use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, PoisonError};

use betterlite_router::budget_windows::budget::DeploymentLimits;
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_budgets::{BudgetObserver, Filter, WindowSource};
use betterlite_router::routing_value_store::Clock;
use indexmap::IndexMap;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::applied::deployment_budget;
use super::logger::register_budget_logger;
use super::{Installed, Providers, Runtime, Slot, fill, period_inputs};
use crate::routing::budget_windows::{PeriodParser, deployment_limit};
use crate::state::ServerState;

// The router may outlive the server. Only a registration needs to acquire its state.
type ServerLookup = Box<dyn Fn() -> Option<Arc<ServerState>> + Send + Sync>;

pub(super) struct Owner {
    server: ServerLookup,
    tasks: TaskTracker,
    clock: Clock,
    runtime: Handle,
}

// Keep the last edit per id, including removals that may still appear in the published catalog.
pub(super) type Changes = IndexMap<String, DeploymentLimits>;

pub(crate) struct Selection<'slot> {
    pub(crate) runtime: &'slot Runtime,
    providers: &'slot Providers,
}

impl<'slot> Selection<'slot> {
    pub(crate) fn filter(
        self,
        observer: Option<&'slot dyn BudgetObserver>,
    ) -> Filter<'slot, &'slot dyn WindowSource> {
        Filter {
            windows: &self.runtime.windows,
            cache: self.runtime.increments.cache.as_ref(),
            providers: self.providers,
            observer,
        }
    }
}

impl Debug for Slot {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Slot")
            .field("installed", &self.current().is_some())
            .finish_non_exhaustive()
    }
}

impl Slot {
    #[must_use]
    pub fn current(&self) -> Option<&Arc<Installed>> {
        self.active.load().as_ref()?;
        self.borrowed.get()
    }

    // B10417 borrows the cache and providers even when an affinity callback runs before the filter.
    pub(crate) fn get(&self) -> Option<Selection<'_>> {
        let installed = self.current()?;
        Some(Selection {
            runtime: &installed.runtime,
            providers: &installed.providers,
        })
    }

    pub(crate) fn initialized(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
            || self.current().is_some()
    }

    pub(super) fn attach(&self, state: &Arc<ServerState>, tasks: &TaskTracker, clock: Clock) {
        let server = Arc::downgrade(state);
        self.owner.store(Some(Arc::new(Owner {
            server: Box::new(move || server.upgrade()),
            tasks: tasks.clone(),
            clock,
            runtime: Handle::current(),
        })));
    }

    pub(super) fn begin(&self) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.is_some() || self.current().is_some() {
            return false;
        }
        *pending = Some(Changes::new());
        true
    }

    pub(super) fn finish(&self, installed: Option<Arc<Installed>>) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let (Some(active), Some(edits)) = (installed, pending.take()) else {
            return;
        };
        active.runtime.windows.rcu(|initial| {
            let mut windows = initial.as_ref().clone();
            for limits in edits.values() {
                windows.sync_deployment_budget(limits);
            }
            windows
        });
        if self.borrowed.set(Arc::clone(&active)).is_err() {
            tracing::warn!("the router already has a budget limiter");
            return;
        }
        self.active.store(Some(active));
        drop(pending);
    }

    pub fn registered(&self, spec: &DeploymentSpec) {
        let Some(id) = spec.id() else {
            return;
        };
        let Some(owner) = self.owner.load_full() else {
            return;
        };
        let Some(state) = (owner.server)() else {
            return;
        };
        let limits = read_limits(&state, spec);
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(installed) = self.active.load_full() {
            drop(pending);
            installed.runtime.sync_deployment(&limits);
            return;
        }
        if let Some(edits) = pending.as_mut() {
            edits.insert(id.to_owned(), limits);
            return;
        }
        if limits.max_budget.is_none() || limits.period.is_none() {
            return;
        }
        *pending = Some(Changes::from([(id.to_owned(), limits)]));
        drop(pending);
        let tasks = owner.tasks.clone();
        let clock = Arc::clone(&owner.clock);
        let _install = owner
            .tasks
            .spawn_on(install_live(state, tasks, clock), &owner.runtime);
    }

    pub fn released(&self, model_id: &str) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(edits) = pending.as_mut() {
            edits.insert(
                model_id.to_owned(),
                DeploymentLimits {
                    model_id: Some(model_id.to_owned()),
                    max_budget: None,
                    period: None,
                },
            );
            return;
        }
        let installed = self.active.load_full();
        drop(pending);
        if let Some(active) = installed {
            active.runtime.unregister_deployment(model_id);
        }
    }
}

fn read_limits(state: &ServerState, spec: &DeploymentSpec) -> DeploymentLimits {
    let (now, database) = period_inputs(state);
    let parser = PeriodParser {
        now,
        timezone: None,
        database: &database,
    };
    let budget = deployment_budget(spec);
    let id = spec.id();
    deployment_limit(
        id.map(str::to_owned),
        &budget,
        "litellm_params.budget_duration",
        parser,
    )
    .unwrap_or_else(|error| {
        tracing::warn!(?id, %error, "invalid deployment budget duration");
        DeploymentLimits {
            model_id: id.map(str::to_owned),
            max_budget: budget.max_budget,
            period: None,
        }
    })
}

async fn install_live(state: Arc<ServerState>, tasks: TaskTracker, clock: Clock) {
    let mut windows = BudgetWindows::default();
    if let Some(router) = state.shared.router.get() {
        for spec in &router.catalog_snapshot().models {
            windows.register_deployment_budget(&read_limits(&state, spec));
        }
    }
    fill(&state, &tasks, windows, clock).await;
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    register_budget_logger(&state, &mut registry);
}
