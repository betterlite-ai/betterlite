use std::convert::Infallible;
use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowError;
use betterlite_db::table_ops::{FailureFuture, FailureSink, TableFailureEvent, TableOpsError};
use betterlite_db::tool_spend::RetryPause;
use betterlite_logging::alert_dispatch::{Alert, AlertLevel};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::REDACTED;
use betterlite_server::proxy_logging::state::{ProxyLogging, values};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use indexmap::IndexMap;

use crate::config_boot::alerting::{AlertingPort, AlertingUpdate};
use crate::config_boot::error::ConfigBootError;
use crate::db_config_overlay::state::{ConfigRowReader, RuntimeEffect, RuntimeSink};

mod alerting;
mod rows;
mod tests;

use alerting::{AlertingError, AlertingInput, Converted, convert, parse_names};

pub struct LiveRuntimeSink {
    pub logging: Arc<ProxyLogging>,
    pub overrides: Arc<RuntimeOverrides>,
}

#[derive(Clone, Copy)]
enum AlertingField {
    Args,
    Types,
    Webhook,
}

impl LiveRuntimeSink {
    fn alerting_threshold(&self) -> f64 {
        self.logging
            .slack_alerting()
            .snapshot()
            .settings
            .alerting_threshold_seconds
    }

    fn apply_alerting(&self, values: Vec<JsonValue>) {
        match parse_names(values) {
            Ok(names) => {
                let input = AlertingInput {
                    alerting: Some(names.as_slice()),
                    alerting_threshold: None,
                    alert_types: None,
                    alerting_args: None,
                    alert_to_webhook_url: None,
                    alert_type_config: None,
                };
                self.apply_alerting_input(&input);
            }
            Err(error) => tracing::error!("{error}"),
        }
    }

    fn apply_alerting_field(&self, field: AlertingField, value: &JsonValue) {
        let input = match field {
            AlertingField::Args => AlertingInput {
                alerting: None,
                alerting_threshold: Some(self.alerting_threshold()),
                alert_types: None,
                alerting_args: Some(value),
                alert_to_webhook_url: None,
                alert_type_config: None,
            },
            AlertingField::Types => AlertingInput {
                alerting: None,
                alerting_threshold: None,
                alert_types: Some(value),
                alerting_args: None,
                alert_to_webhook_url: None,
                alert_type_config: None,
            },
            AlertingField::Webhook => AlertingInput {
                alerting: None,
                alerting_threshold: None,
                alert_types: None,
                alerting_args: None,
                alert_to_webhook_url: Some(value),
                alert_type_config: None,
            },
        };
        self.apply_alerting_input(&input);
    }

    fn apply_alerting_input(&self, input: &AlertingInput<'_>) {
        match convert(input) {
            Ok(converted) => log_error(apply_converted(&self.logging, converted)),
            Err(error) => tracing::error!("{error}"),
        }
    }
}

fn apply_converted(logging: &ProxyLogging, converted: Converted) -> Result<(), AlertingError> {
    for warning in converted.unsupported {
        tracing::error!("[Non-Blocking Error] {warning}");
    }
    values::update_values(logging, converted.update)
        .map_err(|source| AlertingError::Apply { source })
}

fn log_error<E>(result: Result<(), E>)
where
    E: Display,
{
    if let Err(error) = result {
        tracing::error!("{error}");
    }
}

impl RuntimeSink for LiveRuntimeSink {
    fn apply(&self, effect: RuntimeEffect) {
        match effect {
            RuntimeEffect::Alerting(values) => self.apply_alerting(values),
            RuntimeEffect::AlertingArgs(value) => {
                self.apply_alerting_field(AlertingField::Args, &value);
            }
            RuntimeEffect::AlertTypes(value) => {
                self.apply_alerting_field(AlertingField::Types, &value);
            }
            RuntimeEffect::AlertToWebhookUrl(value) => {
                self.apply_alerting_field(AlertingField::Webhook, &value);
            }
            RuntimeEffect::LitellmSetting { key, value } => {
                self.overrides.set(key, value);
            }
            RuntimeEffect::UserUrlAllowedHosts(hosts) => {
                log_error(self.overrides.set_user_url_allowed_hosts(hosts));
            }
            RuntimeEffect::UserUrlValidation(enabled) => {
                self.overrides.set_user_url_validation(enabled);
            }
            RuntimeEffect::ProviderUrlAllowedHosts(hosts) => {
                log_error(self.overrides.set_provider_url_allowed_hosts(hosts));
            }
        }
    }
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
        rows::read_config_param(
            self.store.as_ref(),
            name,
            self.clock.as_ref(),
            self.pause.as_ref(),
            self.failures.as_ref(),
        )
        .await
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

pub struct ProxyLoggingFailureSink {
    pub logging: Arc<ProxyLogging>,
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
        let redacted = redact_failure_message(&message);
        let alert_message = format!("DB read/write call failed: {redacted}");
        let logging = Arc::clone(&self.logging);
        Box::pin(async move {
            let metadata: IndexMap<String, Json> = IndexMap::new();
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
            if let Err(error) = logging.slack_alerting().send_alert(alert).await {
                tracing::error!("the db failure alert could not be sent: {error}");
            }
        })
    }
}

fn redact_failure_message(text: &str) -> String {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_or_else(
        |_| REDACTED.to_owned(),
        |redactor| redactor.redact_string(text),
    )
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
