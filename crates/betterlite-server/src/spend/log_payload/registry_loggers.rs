use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::active::active_loggers;
use betterlite_logging::spend_bodies::support::Fields;

use super::dates::DetailDates;
use super::ports::{ActiveLoggers, ColdStorageReader, PayloadLogger};

// the live registry deployment sync and prompt loading write at runtime, so every call reads it again
pub struct RegistryLoggers {
    pub registry: Arc<RwLock<CallbackRegistry>>,
}

// an Arc<dyn CallbackLogger> can't coerce to a port's trait object, so each adapter forwards its one method
struct RegistryPayloadLogger {
    logger: Arc<dyn CallbackLogger>,
}

struct RegistryColdReader {
    logger: Arc<dyn CallbackLogger>,
}

impl ActiveLoggers for RegistryLoggers {
    // the std guard is not Send, so it drops at the end of the statement, before any reader awaits
    fn payload_loggers(&self) -> Vec<Arc<dyn PayloadLogger>> {
        let active = active_loggers(&self.registry.read().unwrap_or_else(PoisonError::into_inner));
        active
            .into_iter()
            .filter(|candidate| candidate.payload_reader().is_some())
            .map(|logger| {
                let adapter: Arc<dyn PayloadLogger> = Arc::new(RegistryPayloadLogger { logger });
                adapter
            })
            .collect()
    }

    fn cold_storage_logger(&self, callback_name: &str) -> Option<Arc<dyn ColdStorageReader>> {
        let active = active_loggers(&self.registry.read().unwrap_or_else(PoisonError::into_inner));
        let logger = active
            .into_iter()
            .find(|candidate| candidate.callback_name() == callback_name)?;
        Some(Arc::new(RegistryColdReader { logger }))
    }
}

#[async_trait]
impl PayloadLogger for RegistryPayloadLogger {
    async fn request_response_payload(
        &self,
        request_id: &str,
        window: &DetailDates,
    ) -> Result<Option<BTreeMap<String, JsonData>>, LoggerError> {
        // payload_loggers kept only the loggers that have a reader
        let Some(reader) = self.logger.payload_reader() else {
            return Ok(None);
        };
        let found = reader
            .request_response_payload(request_id, window.start_time_utc, window.end_time_utc)
            .await?;
        let Some(fields) = found else {
            return Ok(None);
        };
        let payload: BTreeMap<String, JsonData> = serde_json::to_value(fields)
            .and_then(serde_json::from_value)
            .map_err(|source| LoggerError::Delivery {
                callback: self.logger.callback_name().to_owned(),
                message: source.to_string(),
            })?;
        Ok(Some(payload))
    }
}

#[async_trait]
impl ColdStorageReader for RegistryColdReader {
    async fn proxy_server_request(&self, object_key: &str) -> Result<Option<Fields>, LoggerError> {
        self.logger.cold_storage_request(object_key).await
    }
}
