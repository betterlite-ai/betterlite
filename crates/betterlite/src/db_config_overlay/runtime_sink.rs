use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowError;
use betterlite_db::table_ops::{FailureFuture, FailureSink, TableFailureEvent, TableOpsError};
use betterlite_db::tool_spend::RetryPause;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server_ops::config_fields::rows::{TableConfigFieldRows, TableRowPorts};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;

use crate::config_boot::alerting::{AlertingPort, AlertingUpdate};
use crate::config_boot::error::ConfigBootError;
use crate::db_config_overlay::state::ConfigRowReader;

mod alerting;
mod effects;
pub mod redaction;
pub(crate) mod rows;
mod tests;

use alerting::{AlertingInput, apply_converted, convert};
use redaction::AlertRedactor;

pub struct LiveRuntimeSink {
    pub logging: Arc<ProxyLogging>,
    pub overrides: Arc<RuntimeOverrides>,
}

pub struct DatabaseConfigRows {
    pub store: Arc<PostgresStore>,
    pub clock: Arc<dyn WriteClock>,
    pub pause: Arc<dyn RetryPause>,
    pub failures: Arc<dyn FailureSink<Infallible>>,
}

impl DatabaseConfigRows {
    // The typed reader contract keeps TableOpsError, including the timed-out operation, as the cause.
    pub async fn config_param_typed(
        &self,
        name: &str,
    ) -> Result<Option<JsonValue>, TableOpsError<Infallible>> {
        let rows = TableConfigFieldRows {
            store: Arc::clone(&self.store),
        };
        let ports = TableRowPorts {
            clock: self.clock.as_ref(),
            pause: self.pause.as_ref(),
            failures: self.failures.as_ref(),
        };
        rows.config_param_typed(name, &ports).await
    }
}

#[async_trait]
impl ConfigRowReader for DatabaseConfigRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, DbError<RowError>> {
        self.config_param_typed(name)
            .await
            .map_err(rows::into_db_error)
    }
}

#[must_use]
pub fn is_row_transport_failure(error: &DbError<RowError>) -> bool {
    rows::preserved_table_error(error).map_or_else(
        || is_native_transport_error(error),
        |table| {
            matches!(
                table,
                TableOpsError::Timeout {
                    operation: "acquire",
                    ..
                }
            )
        },
    )
}

pub struct ProxyLoggingFailureSink {
    pub logging: Arc<ProxyLogging>,
    pub redactor: Arc<AlertRedactor>,
}

impl FailureSink<Infallible> for ProxyLoggingFailureSink {
    fn record(&self, event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        if !self
            .logging
            .alert_types()
            .contains(&AlertType::DbExceptions)
        {
            return Box::pin(async {});
        }
        let mut message = event.error.to_string();
        message.extend(event.traceback.chars().take(1000));
        let redacted = self.redactor.redact(&message);
        let alert_message = format!("DB read/write call failed: {redacted}");
        Box::pin(async move {
            let metadata = IndexMap::new();
            let alert = Alert {
                message: &alert_message,
                level: AlertLevel::High,
                alert_type: AlertType::DbExceptions,
                alerting_metadata: &metadata,
                user_info: None,
                request_model: None,
                api_base: None,
                kwargs: &metadata,
            };
            if let Err(error) = self.logging.slack_alerting().send_alert(alert).await {
                tracing::error!("the db failure alert could not be sent: {error}");
            }
            if has_sentry_destination(self.logging.as_ref()) {
                tracing::error!(
                    "the db failure alert could not be sent: Missing SENTRY_DSN from environment"
                );
            }
        })
    }
}

fn has_sentry_destination(logging: &ProxyLogging) -> bool {
    logging
        .alerting()
        .is_some_and(|destinations| destinations.contains(&AlertDestination::Sentry))
}

pub struct ProxyLoggingAlerts {
    pub logging: Arc<ProxyLogging>,
}

impl AlertingPort for ProxyLoggingAlerts {
    fn update_alerting(&self, update: &AlertingUpdate<'_>) -> Result<(), ConfigBootError> {
        let input = AlertingInput {
            alerting: Some(update.alerting),
            alerting_threshold: update.alerting_threshold,
            alert_types: update.alert_types,
            alerting_args: update.alerting_args,
            alert_to_webhook_url: update.alert_to_webhook_url,
            alert_type_config: update.alert_type_config,
        };
        convert(&input)
            .and_then(|converted| apply_converted(&self.logging, converted))
            .map_err(|source| ConfigBootError::Step {
                step: "updating the alerting settings",
                source: Box::new(source),
            })
    }

    fn add_alerting_logger(
        &self,
        name: &str,
        _alerting_args: Option<&JsonValue>,
    ) -> Result<(), ConfigBootError> {
        Err(ConfigBootError::Step {
            step: "initializing a custom alerting logger",
            source: Box::new(AlertingLoggerError {
                name: name.to_owned(),
            }),
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the {name} custom alerting logger is not supported")]
struct AlertingLoggerError {
    name: String,
}
