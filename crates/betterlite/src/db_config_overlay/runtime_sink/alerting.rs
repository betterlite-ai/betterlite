use std::collections::BTreeMap;

use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_server::proxy_logging::state::values;
use betterlite_server::proxy_logging::state::{
    ProxyLogging, ProxyLoggingError, ProxyLoggingUpdate,
};
use serde::de::DeserializeOwned;

#[derive(Debug, thiserror::Error)]
pub(super) enum AlertingError {
    #[error("the {field} setting could not be read: {source}")]
    Parse {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("the alerting settings could not be applied: {source}")]
    Apply {
        #[source]
        source: ProxyLoggingError,
    },
}

pub(super) struct AlertingInput {
    pub(super) alerting: Option<JsonValue>,
    pub(super) alerting_threshold: Option<f64>,
    pub(super) alert_types: Option<JsonValue>,
    pub(super) alerting_args: Option<JsonValue>,
    pub(super) alert_to_webhook_url: Option<JsonValue>,
    pub(super) alert_type_config: Option<JsonValue>,
}

pub(super) fn apply_update(
    logging: &ProxyLogging,
    input: AlertingInput,
) -> Result<(), AlertingError> {
    let mut update = convert(input)?;
    if only_args(&update) {
        let threshold = logging
            .slack_alerting()
            .snapshot()
            .settings
            .alerting_threshold_seconds;
        update.alerting_threshold = Some(threshold);
    }
    values::update_values(logging, update).map_err(|source| AlertingError::Apply { source })
}

fn convert(input: AlertingInput) -> Result<ProxyLoggingUpdate, AlertingError> {
    let names = parse_setting::<Vec<String>>("alerting", input.alerting)?;
    let alert_types = parse_setting::<Vec<AlertType>>("alert_types", input.alert_types)?;
    let alerting_args = parse_setting::<RawAlertingArgs>("alerting_args", input.alerting_args)?;
    let webhooks = parse_setting::<BTreeMap<AlertType, RawWebhookUrl>>(
        "alert_to_webhook_url",
        input.alert_to_webhook_url,
    )?;
    let type_config = parse_setting::<BTreeMap<AlertType, RawAlertTypeConfig>>(
        "alert_type_config",
        input.alert_type_config,
    )?;
    let destinations = names.map(|names| {
        names
            .iter()
            .filter_map(|name| destination(name))
            .collect::<Vec<AlertDestination>>()
    });
    Ok(ProxyLoggingUpdate {
        alerting: destinations,
        alerting_threshold: input.alerting_threshold,
        alert_types,
        alerting_args,
        alert_to_webhook_url: webhooks,
        alert_type_config: type_config,
        redis_cache: None,
    })
}

fn parse_setting<T>(
    field: &'static str,
    value: Option<JsonValue>,
) -> Result<Option<T>, AlertingError>
where
    T: DeserializeOwned,
{
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(|source| AlertingError::Parse { field, source })
}

fn destination(name: &str) -> Option<AlertDestination> {
    match name {
        "slack" => Some(AlertDestination::Slack),
        "email" => Some(AlertDestination::Email),
        "ms_teams" => Some(AlertDestination::MsTeams),
        "sentry" => Some(AlertDestination::Sentry),
        "webhook" => Some(AlertDestination::Webhook),
        _ => None,
    }
}

const fn only_args(update: &ProxyLoggingUpdate) -> bool {
    update.alerting.is_none()
        && update.alerting_threshold.is_none()
        && update.alert_types.is_none()
        && update.alert_to_webhook_url.is_none()
        && update.alert_type_config.is_none()
        && update.alerting_args.is_some()
}
