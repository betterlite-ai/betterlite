mod tests;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::callback_settings::{CallbackEntry, names::CallbackName};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::otel::shared::SharedOtel;
use super::{CatalogError, CatalogInputs};
use crate::callback_logger::CallbackLogger;
use crate::otel::logger_runtime::LoggerRuntime;
use crate::zerobus::logger::params::configured_params;
use crate::zerobus::logger::payload::RedactionSettings;
use crate::zerobus::logger::{CALLBACK_NAME, ZerobusDeps, ZerobusLogger};

// a catalog built without with_zerobus has no reader for the connection settings, so the name is unavailable
pub fn build(
    inputs: &CatalogInputs,
    _runtime: Option<&LoggerRuntime>,
    _shared: &SharedOtel,
    _in_memory: &mut Vec<Arc<dyn CallbackLogger>>,
    secrets: Option<&LiveSecrets>,
) -> Result<Arc<dyn CallbackLogger>, CatalogError> {
    let Some(live) = secrets else {
        return Err(CatalogError::Unavailable {
            name: CALLBACK_NAME.to_owned(),
        });
    };
    let variables = inputs
        .callback_settings
        .get(CallbackName::Zerobus.as_str())
        .map(CallbackEntry::exposed_variables);
    let params = configured_params(variables.as_ref()).map_err(|error| CatalogError::Init {
        message: error.to_string(),
    })?;
    let settings = &inputs.config.sections;
    let deps = ZerobusDeps {
        params,
        client: None,
        secrets: live.clone(),
        http: inputs.http.clone(),
        clock: Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64()
        }),
        redaction: RedactionSettings {
            turn_off_message_logging: settings.logging_privacy.turn_off_message_logging,
            excluded_fields: settings.payload_exclusions.excluded_fields.clone(),
        },
        tasks: inputs.tracker.clone(),
        shutdown: inputs.shutdown.clone(),
        start_periodic_flush: true,
        max_queue_size: None,
    };
    let logger = ZerobusLogger::new(deps).map_err(|error| CatalogError::Init {
        message: error.to_string(),
    })?;
    Ok(Arc::new(logger))
}
