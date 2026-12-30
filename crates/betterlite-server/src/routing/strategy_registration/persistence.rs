use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use betterlite_cache::write_completion::tracker::CACHE_WRITE_FLUSH_TIMEOUT;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::lifecycle::{shutdown, start};
use betterlite_router::adaptive_persistence::load::{cells_snapshot, load_state_from_db};
use betterlite_router::adaptive_persistence::service::AdaptivePersistence;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, StrategyKey};
use futures_util::future::BoxFuture;
use tokio::time::timeout;

use super::LiveStrategies;
use crate::app::spend::cli_writer_store;
use crate::routing::adaptive_persistence::PostgresAdaptiveStore;
use crate::state::ServerState;
use crate::state::adaptive_persistence::Installed;

// Startup owns the first pass before the slot is published. Later edits need at most one more pass.
#[derive(Default)]
enum Work {
    Idle,
    #[default]
    Scheduled,
    Running,
    Again,
}

#[derive(Default)]
pub(super) struct Persistence {
    work: Mutex<Work>,
    pub(super) entries: Mutex<BTreeMap<StrategyKey, Binding>>,
}

pub(super) struct Binding {
    instance: Weak<AdaptiveEntry>,
    pub(super) service: Option<Installed>,
}

impl LiveStrategies {
    pub(super) fn schedule_load(self: &Arc<Self>) {
        let mut work = self
            .persistence
            .work
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match *work {
            Work::Idle => *work = Work::Scheduled,
            Work::Scheduled => return,
            Work::Running | Work::Again => {
                *work = Work::Again;
                return;
            }
        }
        drop(work);
        let pending = Arc::clone(self);
        let _load = self.tasks.spawn_on(
            async move {
                if let Err(error) = pending.load_persisted().await {
                    tracing::warn!(%error, "could not load the persisted adaptive routing state");
                }
            },
            &self.runtime,
        );
    }

    pub fn load_persisted(&self) -> BoxFuture<'_, Result<(), AdaptivePersistenceError>> {
        Box::pin(async move {
            {
                let mut work = self
                    .persistence
                    .work
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match *work {
                    Work::Scheduled | Work::Idle => *work = Work::Running,
                    Work::Running | Work::Again => {
                        *work = Work::Again;
                        return Ok(());
                    }
                }
            }
            loop {
                let result = self.reconcile_services().await;
                let mut work = self
                    .persistence
                    .work
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if !matches!(*work, Work::Again) {
                    *work = Work::Idle;
                    return result;
                }
                *work = Work::Running;
                if let Err(error) = result {
                    tracing::warn!(%error, "could not load the previous adaptive catalog");
                }
            }
        })
    }

    async fn reconcile_services(&self) -> Result<(), AdaptivePersistenceError> {
        let Some(state) = self.state.upgrade() else {
            return Ok(());
        };
        let published = self.registration.published.load_full();
        let mut active = BTreeMap::new();
        for (model_name, tagged) in &published.adaptive.entries {
            for entry in tagged {
                let key = StrategyKey {
                    model_name: model_name.clone(),
                    tags: entry.tags.clone(),
                };
                active.insert(key, Arc::clone(&entry.strategy));
            }
        }
        let retired = self.persistence.retire_missing(&mut active);
        // Flush the old instance before reading the replacement's deltas, even when their names match.
        for service in retired {
            shutdown(&service).await;
        }
        for (key, strategy) in active {
            self.load_entry(&state, key, &strategy).await?;
        }
        Ok(())
    }

    async fn load_entry(
        &self,
        state: &Arc<ServerState>,
        key: StrategyKey,
        strategy: &Arc<AdaptiveEntry>,
    ) -> Result<(), AdaptivePersistenceError> {
        let sampler = (self.registration.ports.sampler)();
        let Some(parts) = strategy.persistence_parts(sampler) else {
            return Ok(());
        };
        let service = if let Some(store) = cli_writer_store(state) {
            let adapter = Arc::new(PostgresAdaptiveStore { store });
            let installed = Arc::new(AdaptivePersistence::new(adapter, parts)?);
            // A missed initial read must leave the router able to flush subsequent observations.
            match timeout(CACHE_WRITE_FLUSH_TIMEOUT, load_state_from_db(&installed)).await {
                Ok(_) => strategy.adopt_cells(&cells_snapshot(&installed)),
                Err(error) => {
                    tracing::warn!(%error, router = %key.model_name, "adaptive state load timed out");
                }
            }
            start(&installed);
            Some(installed)
        } else {
            None
        };
        let binding = Binding {
            instance: Arc::downgrade(strategy),
            service,
        };
        self.persistence
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, binding);
        Ok(())
    }
}

impl Persistence {
    fn retire_missing(
        &self,
        active: &mut BTreeMap<StrategyKey, Arc<AdaptiveEntry>>,
    ) -> Vec<Installed> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let mut retired = Vec::new();
        entries.retain(|key, binding| {
            if active
                .get(key)
                .is_some_and(|entry| Weak::ptr_eq(&binding.instance, &Arc::downgrade(entry)))
            {
                active.remove(key);
                return true;
            }
            if let Some(service) = binding.service.take() {
                retired.push(service);
            }
            false
        });
        drop(entries);
        retired
    }
}
