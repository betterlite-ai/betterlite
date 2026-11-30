use std::sync::Arc;

use crate::alerting::runtime::update::RuntimeUpdate;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingError, ProxyLoggingUpdate};

// LiteLLM's ProxyLogging.update_values, with a Redis cache reaching the usage cache and its consumers
impl ProxyLogging {
    pub fn update_values(&self, update: ProxyLoggingUpdate) -> Result<(), ProxyLoggingError> {
        let ProxyLoggingUpdate {
            alerting,
            alerting_threshold,
            alert_types,
            alerting_args,
            alert_to_webhook_url,
            alert_type_config,
            redis_cache,
        } = update;
        let updated_slack_alerting = alerting.is_some()
            || alerting_threshold.is_some()
            || alert_types.is_some()
            || alert_to_webhook_url.is_some()
            || alert_type_config.is_some();
        if updated_slack_alerting {
            let alerting_configured = alerting.is_some() || self.alerting().is_some();
            // LiteLLM schedules before the SlackAlerting update can raise, so a bad args value keeps the task
            self.ensure_deprecation_check_scheduled(alerting_configured);
            self.slack_alerting().update_values(RuntimeUpdate {
                alerting,
                alerting_threshold_seconds: alerting_threshold,
                alert_types,
                alerting_args,
                alert_type_config,
                alert_to_webhook_url,
                router: None,
            })?;
            self.register_alert_loggers();
        }
        if let Some(redis) = redis_cache {
            self.internal_usage_cache()
                .attach_redis_cache(Some(Arc::clone(&redis)), None);
            for consumer in &self.redis_attachments {
                consumer.attach_redis(Arc::clone(&redis));
            }
        }
        Ok(())
    }
}
