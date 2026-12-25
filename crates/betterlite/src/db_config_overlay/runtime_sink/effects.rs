use std::fmt::Display;

use betterlite_config::sections::settings::JsonValue;

use super::LiveRuntimeSink;
use super::alerting::{AlertingInput, apply_converted, convert, parse_names};
use crate::db_config_overlay::state::{RuntimeEffect, RuntimeSink};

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
