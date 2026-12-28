mod alert_types;
pub mod callback;
pub mod email;
pub mod failure_alerts;
pub mod ports;
mod provider_error;
pub(crate) mod tests;

use std::sync::Arc;

use betterlite_http::proxy::transport_error::TransportError;
use betterlite_redact::error::RedactionError;
use serde::de::value::Error as NameError;

use self::callback::{AlertLatencyLogger, AlertMetricsLogger};
use self::email::legacy_email;
use self::failure_alerts::{FailureRefill, fill_from_server};
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::proxy_logging::state::alerts::{install_alert_loggers, install_failure_refill};
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub enum AlertBindingError {
    #[error(transparent)]
    Runtime(#[from] AlertRuntimeError<TransportError>),
    #[error("the alert type {name} has no db failure alert counterpart")]
    AlertType {
        name: String,
        #[source]
        source: NameError,
    },
    #[error(transparent)]
    Redaction(#[from] RedactionError),
}

// the server's alert loggers, legacy email and db failure alerts; a second call over the same state adds no handle
pub fn install(state: &Arc<ServerState>) -> Result<(), AlertBindingError> {
    let logging = &state.shared.proxy_logging;
    let attached = logging
        .slack_alerting()
        .attach_email_port(legacy_email(state));
    if let Err(error) = attached
        && !matches!(error, AlertRuntimeError::EmailPortAlreadyAttached)
    {
        return Err(AlertBindingError::from(error));
    }
    let refill = Arc::new(FailureRefill {
        state: Arc::downgrade(state),
    });
    if install_failure_refill(logging, refill) {
        let metrics = Arc::new(AlertMetricsLogger {
            state: Arc::downgrade(state),
        });
        let latency = Arc::new(AlertLatencyLogger {
            state: Arc::downgrade(state),
        });
        install_alert_loggers(logging, metrics, latency);
    }
    fill_from_server(state)
}
