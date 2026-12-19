use std::sync::Arc;

use crate::alerting::runtime::update::RuntimeUpdate;
use crate::proxy_logging::startup;
use crate::proxy_logging::state::alerts;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingError, ProxyLoggingUpdate};

pub fn update_values(
    logging: &ProxyLogging,
    update: ProxyLoggingUpdate,
) -> Result<(), ProxyLoggingError> {
    let ProxyLoggingUpdate {
        alerting,
        alerting_threshold,
        alert_types,
        alerting_args,
        alert_to_webhook_url,
        alert_type_config,
        redis_cache,
    } = update;
    // failure_handler reads these three, so a change to any of them builds the db failure alerts again
    let updated_failure_alerts =
        alerting.is_some() || alerting_threshold.is_some() || alert_types.is_some();
    let updated_slack_alerting = alerting.is_some()
        || alerting_threshold.is_some()
        || alert_types.is_some()
        || alert_to_webhook_url.is_some()
        || alert_type_config.is_some();
    if updated_slack_alerting {
        let alerting_configured = alerting.is_some() || logging.alerting().is_some();
        // LiteLLM schedules before the SlackAlerting update can raise, so a bad args value keeps the task
        startup::ensure_deprecation_check(logging, alerting_configured);
        logging.slack_alerting().update_values(RuntimeUpdate {
            alerting,
            alerting_threshold_seconds: alerting_threshold,
            alert_types,
            alerting_args,
            alert_type_config,
            alert_to_webhook_url,
            router: None,
        })?;
        alerts::register_alert_loggers(logging);
        if updated_failure_alerts {
            alerts::refill_failure_alerts(logging);
        }
    }
    if let Some(redis) = redis_cache {
        let usage_cache = logging.internal_usage_cache();
        usage_cache.attach_redis_cache(Some(Arc::clone(&redis)), None);
        for consumer in &logging.redis_attachments {
            consumer.attach_redis(Arc::clone(&redis));
        }
    }
    Ok(())
}
