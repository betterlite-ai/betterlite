use std::collections::BTreeMap;

use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_server::proxy_logging::state::{ProxyLoggingError, ProxyLoggingUpdate};
use serde::Deserialize;
use serde_json::Number;

#[derive(Debug, thiserror::Error)]
pub(super) enum AlertingError {
    #[error("the {field} setting could not be read")]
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

#[derive(Debug, thiserror::Error)]
#[error("the {name} alerting destination is not supported")]
pub(super) struct UnsupportedDestinationError {
    name: String,
}

pub(super) struct AlertingInput<'value> {
    pub(super) alerting: Option<&'value [String]>,
    pub(super) alerting_threshold: Option<f64>,
    pub(super) alert_types: Option<&'value JsonValue>,
    pub(super) alerting_args: Option<&'value JsonValue>,
    pub(super) alert_to_webhook_url: Option<&'value JsonValue>,
    pub(super) alert_type_config: Option<&'value JsonValue>,
}

impl<'value> AlertingInput<'value> {
    #[must_use]
    pub(super) const fn empty() -> Self {
        Self {
            alerting: None,
            alerting_threshold: None,
            alert_types: None,
            alerting_args: None,
            alert_to_webhook_url: None,
            alert_type_config: None,
        }
    }
}

pub(super) struct Converted {
    pub(super) update: ProxyLoggingUpdate,
    pub(super) unsupported: Vec<UnsupportedDestinationError>,
}

pub(super) fn parse_names(values: Vec<JsonValue>) -> Result<Vec<String>, AlertingError> {
    values
        .into_iter()
        .map(|entry| {
            serde_json::from_value::<String>(entry).map_err(|source| AlertingError::Parse {
                field: "alerting",
                source,
            })
        })
        .collect()
}

pub(super) fn convert(input: &AlertingInput<'_>) -> Result<Converted, AlertingError> {
    let alert_types = parse_setting::<Vec<AlertType>>("alert_types", input.alert_types)?;
    let alerting_args = parse_args(input.alerting_args)?;
    let webhooks = parse_setting::<BTreeMap<AlertType, RawWebhookUrl>>(
        "alert_to_webhook_url",
        input.alert_to_webhook_url,
    )?;
    let type_config = parse_setting::<BTreeMap<AlertType, RawAlertTypeConfig>>(
        "alert_type_config",
        input.alert_type_config,
    )?;
    let (alerting, unsupported) = input.alerting.map_or_else(
        || (None, Vec::new()),
        |listed| {
            let (supported, warnings) = split_destinations(listed);
            (Some(supported), warnings)
        },
    );
    Ok(Converted {
        update: ProxyLoggingUpdate {
            alerting,
            alerting_threshold: input.alerting_threshold,
            alert_types,
            alerting_args,
            alert_to_webhook_url: webhooks,
            alert_type_config: type_config,
            redis_cache: None,
        },
        unsupported,
    })
}

fn parse_setting<'value, T>(
    field: &'static str,
    setting: Option<&'value JsonValue>,
) -> Result<Option<T>, AlertingError>
where
    T: Deserialize<'value>,
{
    let Some(raw) = setting.filter(|entry| !entry.is_null()) else {
        return Ok(None);
    };
    T::deserialize(raw)
        .map(Some)
        .map_err(|source| AlertingError::Parse { field, source })
}

fn parse_args(setting: Option<&JsonValue>) -> Result<Option<RawAlertingArgs>, AlertingError> {
    let Some(raw) = setting.filter(|entry| !entry.is_null()) else {
        return Ok(None);
    };
    if let Ok(parsed) = RawAlertingArgs::deserialize(raw) {
        return Ok(Some(parsed));
    }
    let normalized = normalized_alerting_args(raw);
    serde_json::from_value(normalized)
        .map(Some)
        .map_err(|source| AlertingError::Parse {
            field: "alerting_args",
            source,
        })
}

fn normalized_alerting_args(raw: &JsonValue) -> JsonValue {
    let JsonValue::Object(fields) = raw else {
        return raw.clone();
    };
    let entries = fields
        .iter()
        .map(|(key, entry)| {
            let value = match entry {
                JsonValue::Number(number) => normalized_alerting_number(key, number),
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::String(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_) => entry.clone(),
            };
            (key.clone(), value)
        })
        .collect();
    JsonValue::Object(entries)
}

fn normalized_alerting_number(key: &str, number: &Number) -> JsonValue {
    if is_money_field(key) {
        return JsonValue::String(number.to_string());
    }
    let canonical = number.as_f64().and_then(Number::from_f64);
    canonical.map_or_else(|| JsonValue::Number(number.clone()), JsonValue::Number)
}

fn is_money_field(key: &str) -> bool {
    matches!(
        key,
        "daily_spend_per_user_threshold"
            | "monthly_spend_per_user_threshold"
            | "spend_anomaly_multiplier"
            | "spend_anomaly_min_spend"
    )
}

fn split_destinations(
    names: &[String],
) -> (Vec<AlertDestination>, Vec<UnsupportedDestinationError>) {
    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    for name in names {
        match destination(name) {
            Some(parsed) => supported.push(parsed),
            None => unsupported.push(UnsupportedDestinationError { name: name.clone() }),
        }
    }
    (supported, unsupported)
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
