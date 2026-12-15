use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_db::database_replica::availability::Availability;
use betterlite_logging::logging_service_events::sink::{ServiceEventError, ServiceEventSink};
use betterlite_logging::logging_service_events::types::ServiceEvent;
use betterlite_server_ops::coord_redis_boot::settings::CoordinationRedisBlock;
use betterlite_server_ops::coordination_redis_settings::store::{
    DatabaseGeneralSettingsStore, persisted_settings,
};

use crate::deployment_sync::ports::DatabaseHandle;

pub(super) struct SharedSink(pub(super) Arc<dyn ServiceEventSink>);

impl ServiceEventSink for SharedSink {
    fn emit(&self, event: &ServiceEvent) -> Result<(), ServiceEventError> {
        self.0.emit(event)
    }
}

pub(super) async fn persisted_redis_block(
    handle: &DatabaseHandle,
) -> Option<CoordinationRedisBlock> {
    let availability = Availability {
        reader_unavailable: AtomicBool::new(
            handle
                .availability
                .reader_unavailable
                .load(Ordering::Relaxed),
        ),
        writer_unavailable: AtomicBool::new(
            handle
                .availability
                .writer_unavailable
                .load(Ordering::Relaxed),
        ),
    };
    let settings = DatabaseGeneralSettingsStore {
        store: Arc::clone(&handle.store),
        availability,
    };
    match persisted_settings(Some(&settings)).await {
        Ok(Some(value)) => Some(CoordinationRedisBlock { value }),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!("Could not read coordination_redis from the database: {error}");
            None
        }
    }
}
