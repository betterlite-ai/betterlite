use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use betterlite_cache::write_completion::tracker::CACHE_WRITE_FLUSH_TIMEOUT;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::lifecycle::{shutdown, start};
use betterlite_router::adaptive_persistence::load::load_applied_cells;
use betterlite_router::adaptive_persistence::service::AdaptivePersistence;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, StrategyKey};
use tokio::time::timeout;

use super::{AdaptiveObservations, LiveStrategies};
use crate::app::spend::cli_writer_store;
use crate::routing::adaptive_persistence::AdaptiveStoreError;
use crate::routing::adaptive_persistence::PostgresAdaptiveStore;
use crate::routing::automatic_router_pipeline::feedback;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_router::adaptive_feedback::AdaptiveFeedback;
use betterlite_router::adaptive_persistence::key::{SessionKey, StateKey};
use betterlite_router::adaptive_persistence::store::{
    AdaptiveStore, SessionValues, StateDelta, StateRow,
};
use betterlite_router::adaptive_selection::StateSnapshot;
use betterlite_server_ops::root_routes::{FRESH_ROUTER, RouterLive};

pub(in crate::routing) type Installed = Arc<AdaptivePersistence<QueueStore>>;

// The bounded aggregators exist even without a writer. At capacity a local drain has no database work.
pub(in crate::routing) struct QueueStore(Option<PostgresAdaptiveStore>);

#[async_trait]
impl AdaptiveStore for QueueStore {
    type Error = AdaptiveStoreError;

    async fn find_state_rows(&self, router: &str) -> Result<Vec<StateRow>, Self::Error> {
        match &self.0 {
            Some(store) => store.find_state_rows(router).await,
            None => Ok(Vec::new()),
        }
    }

    async fn increment_state(&self, key: &StateKey, delta: StateDelta) -> Result<(), Self::Error> {
        match &self.0 {
            Some(store) => store.increment_state(key, delta).await,
            None => Ok(()),
        }
    }

    async fn upsert_session(
        &self,
        key: &SessionKey,
        values: &SessionValues,
    ) -> Result<(), Self::Error> {
        match &self.0 {
            Some(store) => store.upsert_session(key, values).await,
            None => Ok(()),
        }
    }
}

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
    logger: OnceLock<()>,
    pub(super) entries: Mutex<BTreeMap<StrategyKey, Binding>>,
}

pub(super) struct Binding {
    instance: Weak<AdaptiveEntry>,
    pub(super) service: Option<Installed>,
    feedback: Option<Arc<Mutex<AdaptiveFeedback>>>,
}

impl LiveStrategies {
    // A replacement may have the same model and tags while the old service is still draining.
    pub(in crate::routing) fn observations(
        &self,
        key: &StrategyKey,
        strategy: &Arc<AdaptiveEntry>,
    ) -> Option<AdaptiveObservations> {
        let entries = self
            .persistence
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let binding = entries.get(key)?;
        if !Weak::ptr_eq(&binding.instance, &Arc::downgrade(strategy)) {
            return None;
        }
        Some(AdaptiveObservations {
            feedback: Arc::clone(binding.feedback.as_ref()?),
            service: Arc::clone(binding.service.as_ref()?),
        })
    }

    pub(crate) async fn observed(&self, now: u64) -> Vec<Vec<(StateSnapshot, RouterLive)>> {
        let published = self.registration.published.load_full();
        let mut routers = Vec::new();
        for (model_name, tagged) in &published.adaptive.entries {
            let mut rows = Vec::new();
            for entry in tagged {
                let Some(snapshot) = entry.strategy.snapshot() else {
                    continue;
                };
                let key = StrategyKey {
                    model_name: model_name.clone(),
                    tags: entry.tags.clone(),
                };
                let mut live = FRESH_ROUTER;
                if let Some(source) = self.observations(&key, &entry.strategy) {
                    live.queue = source.service.queue_size().await;
                    let feedback = source
                        .feedback
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    live.feedback = feedback.counters();
                    live.feedback_contexts_live = feedback.live_feedback_context_count(now);
                }
                rows.push((snapshot, live));
            }
            routers.push(rows);
        }
        routers
    }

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

    pub async fn load_persisted(&self) -> Result<(), AdaptivePersistenceError> {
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
        let writer = cli_writer_store(state).map(|store| PostgresAdaptiveStore { store });
        let store = Arc::new(QueueStore(writer));
        let backed = store.0.is_some();
        let installed = Arc::new(AdaptivePersistence::new(store, parts)?);
        if backed {
            // A missed initial read must leave the router able to flush subsequent observations.
            match timeout(CACHE_WRITE_FLUSH_TIMEOUT, load_applied_cells(&installed)).await {
                Ok(cells) => strategy.adopt_cells(&cells),
                Err(error) => {
                    tracing::warn!(%error, router = %key.model_name, "adaptive state load timed out");
                }
            }
            start(&installed);
        }
        self.persistence
            .logger
            .get_or_init(|| feedback::register(state));
        let binding = Binding {
            instance: Arc::downgrade(strategy),
            feedback: AdaptiveFeedback::new(key.model_name.clone())
                .inspect_err(|error| tracing::warn!(%error, "adaptive feedback unavailable"))
                .ok()
                .map(|feedback| Arc::new(Mutex::new(feedback))),
            service: Some(installed),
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
            retired.extend(binding.service.take());
            false
        });
        retired
    }
}
