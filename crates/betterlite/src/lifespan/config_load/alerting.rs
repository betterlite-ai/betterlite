use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_server::proxy_logging::state::ProxyLogging;

use super::error::ConfigLoadError;
use super::values::convert_node;
use crate::config_boot::alerting::load_alerting_settings;
use crate::db_config_overlay::runtime_sink::ProxyLoggingAlerts;

pub fn apply_alerting(config: &Config, logging: Arc<ProxyLogging>) -> Result<(), ConfigLoadError> {
    let general_settings = config
        .document
        .values
        .get("general_settings")
        .map_or(JsonValue::Null, |value| {
            convert_node::<JsonValue>(value, &JsonValue::Null)
        });
    let ports = ProxyLoggingAlerts { logging };
    load_alerting_settings(&general_settings, &ports)
        .map_err(|source| ConfigLoadError::ConfigBoot(Box::new(source)))
}
