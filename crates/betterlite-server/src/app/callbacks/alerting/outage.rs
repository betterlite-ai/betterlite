pub mod error;
pub mod router;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_logging::outage_alerts::ports::{
    DeploymentWrite, OutageClock, OutageSender, OutageStore, RegionWrite,
};
use betterlite_logging::outage_alerts::record::{OutageRecord, RegionOutageRecord};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::error::OutageError;
use crate::alerting::runtime::AlertRuntime;

// SlackAlerting's internal_usage_cache: ProxyLogging's DualCache, the same one every other alert reads.
pub struct OutageCache {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
}

impl OutageCache {
    async fn read<Record>(&self, key: &str) -> Result<Option<Record>, OutageError>
    where
        Record: DeserializeOwned,
    {
        let Some(cached) = self.cache.async_get_cache(key, false).await else {
            return Ok(None);
        };
        serde_json::to_value(cached)
            .and_then(serde_json::from_value)
            .map(Some)
            .map_err(OutageError::Record)
    }

    // a write without a ttl takes the cache's own default, as LiteLLM's async_set_cache does
    async fn write<Record>(
        &self,
        key: &str,
        record: &Record,
        ttl_seconds: Option<u32>,
    ) -> Result<(), OutageError>
    where
        Record: Serialize + Sync,
    {
        let value: Json = serde_json::to_value(record)
            .and_then(serde_json::from_value)
            .map_err(OutageError::Record)?;
        let options = CacheOptions {
            ttl: ttl_seconds.map(f64::from),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache.async_set_cache(key, &value, options).await;
        Ok(())
    }
}

#[async_trait]
impl OutageStore for OutageCache {
    type Error = OutageError;

    async fn get_outage_record(&self, key: &str) -> Result<Option<OutageRecord>, Self::Error> {
        self.read(key).await
    }

    async fn set_outage_record(&self, write: DeploymentWrite<'_>) -> Result<(), Self::Error> {
        self.write(write.key, write.record, write.ttl_seconds).await
    }

    async fn get_region_outage_record(
        &self,
        key: &str,
    ) -> Result<Option<RegionOutageRecord>, Self::Error> {
        self.read(key).await
    }

    async fn set_region_outage_record(&self, write: RegionWrite<'_>) -> Result<(), Self::Error> {
        self.write(write.key, write.record, write.ttl_seconds).await
    }
}

// SlackAlerting.send_alert on the live runtime, so a destination or alert type update applies to the next alert
pub struct OutageAlertSender {
    pub runtime: Arc<AlertRuntime>,
}

#[async_trait]
impl OutageSender for OutageAlertSender {
    type Error = OutageError;

    async fn send_outage_alert(&self, message: &str, level: AlertLevel) -> Result<(), Self::Error> {
        let metadata = IndexMap::new();
        let alert = Alert {
            message,
            level,
            alert_type: AlertType::OutageAlerts,
            alerting_metadata: &metadata,
            user_info: None,
            request_model: None,
            api_base: None,
            kwargs: &metadata,
        };
        self.runtime
            .send_alert(alert)
            .await
            .map_err(OutageError::Send)
    }
}

// time.time(): the record's last_updated_at and the message's seconds-ago line
pub struct SystemOutageClock;

impl OutageClock for SystemOutageClock {
    fn now_unix_seconds(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    }
}
