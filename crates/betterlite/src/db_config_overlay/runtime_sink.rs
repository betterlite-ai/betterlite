use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowError;
use betterlite_server::proxy_logging::state::{ProxyLogging, values};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::config_boot::alerting::{AlertingPort, AlertingUpdate};
use crate::config_boot::error::ConfigBootError;
use crate::db_config_overlay::state::{ConfigRowReader, RuntimeEffect, RuntimeSink};

mod alerting;
mod rows;
mod tests;

use alerting::{AlertingError, AlertingInput, convert};

pub struct LiveRuntimeSink {
    pub logging: Arc<ProxyLogging>,
    pub overrides: Arc<RuntimeOverrides>,
}

#[derive(Clone, Copy)]
enum AlertingField {
    Alerting,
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

    fn apply_alerting_field(&self, field: AlertingField, value: JsonValue) {
        let input = match field {
            AlertingField::Alerting => AlertingInput {
                alerting: Some(value),
                alerting_threshold: None,
                alert_types: None,
                alerting_args: None,
                alert_to_webhook_url: None,
                alert_type_config: None,
            },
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
        self.apply_alerting_input(input);
    }

    fn apply_alerting_input(&self, input: AlertingInput) {
        let result = convert(input).and_then(|update| {
            values::update_values(&self.logging, update)
                .map_err(|source| AlertingError::Apply { source })
        });
        if let Err(error) = result {
            tracing::error!("{error}");
        }
    }
}

impl RuntimeSink for LiveRuntimeSink {
    fn apply(&self, effect: RuntimeEffect) {
        match effect {
            RuntimeEffect::Alerting(values) => {
                self.apply_alerting_field(AlertingField::Alerting, JsonValue::Array(values));
            }
            RuntimeEffect::AlertingArgs(value) => {
                self.apply_alerting_field(AlertingField::Args, value);
            }
            RuntimeEffect::AlertTypes(value) => {
                self.apply_alerting_field(AlertingField::Types, value);
            }
            RuntimeEffect::AlertToWebhookUrl(value) => {
                self.apply_alerting_field(AlertingField::Webhook, value);
            }
            RuntimeEffect::LitellmSetting { key, value } => {
                self.overrides.set(key, value);
            }
            RuntimeEffect::UserUrlAllowedHosts(hosts) => {
                self.overrides.set_user_url_allowed_hosts(hosts);
            }
            RuntimeEffect::UserUrlValidation(enabled) => {
                self.overrides.set_user_url_validation(enabled);
            }
            RuntimeEffect::ProviderUrlAllowedHosts(hosts) => {
                self.overrides.set_provider_url_allowed_hosts(hosts);
            }
        }
    }
}

pub struct DatabaseConfigRows {
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl ConfigRowReader for DatabaseConfigRows {
    async fn config_param(&self, name: &str) -> Result<Option<JsonValue>, DbError<RowError>> {
        rows::read_config_param(self.store.as_ref(), name).await
    }
}

pub struct ProxyLoggingAlerts {
    pub logging: Arc<ProxyLogging>,
}

impl AlertingPort for ProxyLoggingAlerts {
    fn update_alerting(&self, update: &AlertingUpdate<'_>) -> Result<(), ConfigBootError> {
        let input = AlertingInput {
            alerting: Some(JsonValue::Array(
                update
                    .alerting
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            )),
            alerting_threshold: update.alerting_threshold,
            alert_types: update.alert_types.cloned(),
            alerting_args: update.alerting_args.cloned(),
            alert_to_webhook_url: update.alert_to_webhook_url.cloned(),
            alert_type_config: update.alert_type_config.cloned(),
        };
        convert(input)
            .and_then(|converted| {
                values::update_values(&self.logging, converted)
                    .map_err(|source| AlertingError::Apply { source })
            })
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
