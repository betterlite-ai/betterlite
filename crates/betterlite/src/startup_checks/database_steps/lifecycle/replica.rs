use super::ProbeGeneration;
use super::postgres::ServingPoolGeneration;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_ops::database_startup::reader::ReaderPool;
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use std::sync::Arc;

pub(super) struct ReaderSlots {
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) generation: Option<Arc<dyn ProbeGeneration>>,
    pub(super) refresh: Option<Arc<dyn CredentialRefresh>>,
}

// a reader the lifecycle inputs name keeps its own probe; otherwise HealthChecker and recreate reach the replica pool start opened
pub(super) fn reader_slots(
    configured: Option<Arc<PostgresStore>>,
    generation: Option<Arc<dyn ProbeGeneration>>,
    pool: Option<&ReaderPool>,
) -> ReaderSlots {
    match (configured, pool) {
        (None, Some(replica)) => {
            let current = generation.unwrap_or_else(|| -> Arc<dyn ProbeGeneration> {
                Arc::new(ServingPoolGeneration {
                    pool: Arc::clone(&replica.pool),
                })
            });
            ReaderSlots {
                store: Some(Arc::new(replica.pool.store())),
                generation: Some(current),
                refresh: Some(Arc::clone(&replica.refresh)),
            }
        }
        (store, _) => ReaderSlots {
            store,
            generation,
            refresh: None,
        },
    }
}
