mod attempt;
mod budget;
pub mod lookup;
pub mod resyncs;
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_guardrails::guardrail_registry::error::RegistryError;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

pub const READ_THROUGH_MISS_TTL: Duration = Duration::from_secs(2);
pub const READ_THROUGH_RESYNC_WINDOW: Duration = Duration::from_secs(5);
pub const READ_THROUGH_MAX_RESYNCS: usize = 20;
pub const MAX_RECENT_MISSES: usize = 1000;

pub trait Resync: Send + Sync {
    fn resync(&self, key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum ResyncError {
    #[error("the registry resync failed: {message}")]
    Failed { message: String },
    #[error("the registry resync failed: {source}")]
    Guardrail {
        #[source]
        source: RegistryError,
    },
}

impl From<RegistryError> for ResyncError {
    fn from(source: RegistryError) -> Self {
        Self::Guardrail { source }
    }
}

pub struct RegistryReadThrough<R: Resync> {
    resync: R,
    miss_ttl: Duration,
    max_resyncs_per_window: usize,
    window: Duration,
    // never held across an await, so the fast path reads it while a resync holds `state`
    recent_misses: Mutex<RecentMisses>,
    state: AsyncMutex<State>,
}

#[derive(Debug, Default)]
struct State {
    window_started_at: Option<Instant>,
    window_resyncs: usize,
}

#[derive(Debug, Default)]
struct RecentMisses {
    entries: BTreeMap<String, Instant>,
}
