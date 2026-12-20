use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use betterlite_cache::write_completion::tracker::CACHE_WRITE_FLUSH_TIMEOUT;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::adaptive_classification::config::{AdaptiveRouterConfig, AdaptiveRouterPreferences};
use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_feedback::snapshot::PersistableSessionSnapshot;
use crate::bandit_math::BanditCell;
use crate::bandit_math::sampler::QualitySampler;
use crate::learning_math::accumulate;

use super::MAX_AGGREGATED_KEYS;
use super::error::AdaptivePersistenceError;
use super::flush::{FlushKind, flush};
use super::key::{SessionKey, StateKey};
use super::load::cold_cells;
use super::store::{AdaptiveStore, StateDelta};

// one (request_type, model) cell per available model, seeded with B339's cold-start prior
pub(super) type Cells = IndexMap<(RequestType, String), BanditCell>;
pub(super) type StateAggregator = IndexMap<StateKey, StateDelta>;
pub(super) type SessionAggregator = IndexMap<SessionKey, PersistableSessionSnapshot>;

// what one adaptive router's persistence is built from; the store comes from the server's adapter
pub struct AdaptivePersistenceParts {
    pub router_name: String,
    pub config: AdaptiveRouterConfig,
    pub preferences: IndexMap<String, AdaptiveRouterPreferences>,
    pub costs: IndexMap<String, Decimal>,
    pub sampler: QualitySampler,
}

// queue_size: the pending counts and the high-water marks LiteLLM reports for its aggregators
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueSize {
    pub state_pending: usize,
    pub session_pending: usize,
    pub max_state_seen: usize,
    pub max_session_seen: usize,
}

pub struct AdaptivePersistence<S> {
    pub(super) router_name: String,
    pub(super) store: Arc<S>,
    pub(super) state: AsyncMutex<StateAggregator>,
    pub(super) sessions: AsyncMutex<SessionAggregator>,
    pub(super) max_state_seen: AtomicUsize,
    pub(super) max_session_seen: AtomicUsize,
    pub(super) cells: RwLock<Cells>,
    // the pristine cold-start cells, so a second load does not add the same persisted delta twice
    pub(super) cold: Cells,
    pub(super) config: AdaptiveRouterConfig,
    pub(super) costs: IndexMap<String, Decimal>,
    pub(super) sampler: Mutex<QualitySampler>,
    pub(super) loaded: AtomicBool,
    pub(super) sync: Mutex<JoinSet<()>>,
}

// The type's one inherent impl: multiple_inherent_impl keeps the loader, the flush and the lifecycle free.
impl<S> AdaptivePersistence<S>
where
    S: AdaptiveStore,
{
    pub fn new(
        store: Arc<S>,
        parts: AdaptivePersistenceParts,
    ) -> Result<Self, AdaptivePersistenceError> {
        let cold = cold_cells(&parts.config, &parts.preferences)?;
        Ok(Self {
            router_name: parts.router_name,
            store,
            state: AsyncMutex::new(IndexMap::new()),
            sessions: AsyncMutex::new(IndexMap::new()),
            max_state_seen: AtomicUsize::new(0),
            max_session_seen: AtomicUsize::new(0),
            cells: RwLock::new(cold.clone()),
            cold,
            config: parts.config,
            costs: parts.costs,
            sampler: Mutex::new(parts.sampler),
            loaded: AtomicBool::new(false),
            sync: Mutex::new(JoinSet::new()),
        })
    }

    // add_state_delta: a seen cell sums in; a new one at the cap flushes within the deadline, then drops
    pub async fn add_state_delta(
        &self,
        request_type: RequestType,
        model_name: &str,
        delta_alpha: f64,
        delta_beta: f64,
    ) -> Result<(), AdaptivePersistenceError> {
        let key = StateKey::new(&self.router_name, request_type, model_name);
        let mut aggregator = self.state.lock().await;
        if aggregator.len() >= MAX_AGGREGATED_KEYS && !aggregator.contains_key(&key) {
            drop(aggregator);
            let flushed = timeout(CACHE_WRITE_FLUSH_TIMEOUT, flush(self, FlushKind::State))
                .await
                .is_ok();
            tracing::warn!(
                router = %self.router_name,
                request_type = %request_type,
                model = %model_name,
                flushed,
                "the adaptive state aggregator is full; the new cell is dropped"
            );
            return Ok(());
        }
        if let Some(current) = aggregator.get_mut(&key) {
            let cell = accumulate(current.cell, delta_alpha, delta_beta)?;
            current.cell = cell;
            current.samples = current.samples.saturating_add(1);
        } else {
            let cell = BanditCell::new(delta_alpha, delta_beta)?;
            aggregator.insert(key, StateDelta { cell, samples: 1 });
        }
        let pending = aggregator.len();
        drop(aggregator);
        self.max_state_seen.fetch_max(pending, Ordering::SeqCst);
        Ok(())
    }

    // add_session_state: the snapshot replaces the previous one for its session row, last write wins
    pub async fn add_session_state(&self, snapshot: PersistableSessionSnapshot) {
        let key = SessionKey::new(
            &snapshot.session_id,
            &snapshot.router_name,
            &snapshot.model_name,
        );
        let mut aggregator = self.sessions.lock().await;
        if aggregator.len() >= MAX_AGGREGATED_KEYS && !aggregator.contains_key(&key) {
            drop(aggregator);
            let flushed = timeout(CACHE_WRITE_FLUSH_TIMEOUT, flush(self, FlushKind::Sessions))
                .await
                .is_ok();
            tracing::warn!(
                router = %self.router_name,
                session_id = %snapshot.session_id,
                model = %snapshot.model_name,
                flushed,
                "the adaptive session aggregator is full; the new snapshot is dropped"
            );
            return;
        }
        aggregator.insert(key, snapshot);
        let pending = aggregator.len();
        drop(aggregator);
        self.max_session_seen.fetch_max(pending, Ordering::SeqCst);
    }

    pub async fn queue_size(&self) -> QueueSize {
        let state_pending = self.state.lock().await.len();
        let session_pending = self.sessions.lock().await.len();
        QueueSize {
            state_pending,
            session_pending,
            max_state_seen: self.max_state_seen.load(Ordering::SeqCst),
            max_session_seen: self.max_session_seen.load(Ordering::SeqCst),
        }
    }
}
