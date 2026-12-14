use std::convert::Infallible;
use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowError;
use betterlite_db::table_ops::{FailureFuture, FailureSink, TableFailureEvent};
use betterlite_db::tool_spend::RetryPause;
use betterlite_server::proxy_logging::state::{ProxyLogging, values};
use betterlite_server_guardrails::failure_hook::alerts::ProxyAlerts;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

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
        let result = parse_names(values).and_then(|names| {
            let input = AlertingInput {
                alerting: Some(names.as_slice()),
                alerting_threshold: None,
                alert_types: None,
                alerting_args: None,
                alert_to_webhook_url: None,
                alert_type_config: None,
            };
            convert(&input).and_then(|converted| apply_converted(&self.logging, converted))
        });
        log_error(result);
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
        let result =
            convert(&input).and_then(|converted| apply_converted(&self.logging, converted));
        log_error(result);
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

#[async_trait]
impl ConfigRowReader for DatabaseConfigRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, DbError<RowError>> {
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

pub struct ProxyAlertsFailureSink {
    pub alerts: Arc<ProxyAlerts>,
}

impl FailureSink<Infallible> for ProxyAlertsFailureSink {
    fn record(&self, event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        let error = ProxyHookError::Other(event.error.to_string());
        let call_type = event.call_type.as_str();
        let duration = event.duration;
        let traceback = event.traceback;
        Box::pin(async move {
            ProxyAlerts::failure_handler(&self.alerts, &error, duration, call_type, &traceback)
                .await;
        })
    }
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
