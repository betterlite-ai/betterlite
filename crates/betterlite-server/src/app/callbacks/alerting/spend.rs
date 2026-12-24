use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_models::decisions::Json;
use chrono::{Local, NaiveDate, Utc};

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::alerting::spend_reports::{SpendAlertCache, SpendAlertClock, SpendAlertSender};

const HOURS_IN_A_DAY: &str = "HOURS_IN_A_DAY";
const DEFAULT_HOURS_IN_A_DAY: u32 = 24;

// The sent markers the spend reports and user spend alerts keep in ProxyLogging's internal usage DualCache.
pub struct SpendCache {
    pub cache: Arc<DualCache<LocalMemoryOps>>,
}

#[async_trait]
impl SpendAlertCache for SpendCache {
    // the callers only ask whether a marker is there, so a value of any other JSON type still counts as sent
    async fn get(&self, key: &str) -> Option<String> {
        match self.cache.async_get_cache(key, false).await? {
            Json::Null => None,
            Json::Text(text) => Some(text),
            value @ (Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                serde_json::to_string(&value).ok()
            }
        }
    }

    async fn set(&self, key: &str, value: &str, ttl_seconds: u64) {
        let options = CacheOptions {
            ttl: num_traits::cast::<u64, f64>(ttl_seconds),
            local_only: false,
            refresh_ttl: false,
        };
        self.cache
            .async_set_cache(key, &Json::Text(value.to_owned()), options)
            .await;
    }
}

// SlackAlerting.send_alert on the live runtime that ProxyLogging holds.
pub struct SpendSender {
    pub runtime: Arc<AlertRuntime>,
}

#[async_trait]
impl SpendAlertSender for SpendSender {
    type Error = AlertRuntimeError<TransportError>;

    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), Self::Error> {
        self.runtime.send_alert(alert).await
    }
}

// datetime.now() for the report windows and datetime.now(timezone.utc) for the user spend pass
pub struct SystemSpendClock;

impl SpendAlertClock for SystemSpendClock {
    fn local_date(&self) -> NaiveDate {
        Local::now().date_naive()
    }

    fn utc_date(&self) -> NaiveDate {
        Utc::now().date_naive()
    }
}

// int(os.getenv("HOURS_IN_A_DAY", 24)), with an empty or non-numeric value read as unset
#[must_use]
pub fn hours_in_a_day(environment: &dyn EnvironmentLookup) -> u32 {
    environment
        .lookup(HOURS_IN_A_DAY)
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_HOURS_IN_A_DAY)
}
