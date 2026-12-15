use std::collections::BTreeMap;
use std::fmt;

use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_redact::structured::REDACTED;
use betterlite_server::proxy_logging::state::{
    ProxyLogging, ProxyLoggingError, ProxyLoggingUpdate, values,
};
use serde::Deserialize;
use serde::de::value::MapDeserializer;

#[derive(thiserror::Error)]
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

impl fmt::Debug for AlertingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse { field, .. } => f
                .debug_struct("AlertingError::Parse")
                .field("field", field)
                .field("source", &REDACTED)
                .finish(),
            Self::Apply { .. } => f
                .debug_struct("AlertingError::Apply")
                .field("source", &REDACTED)
                .finish(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("alerting destination {position} is not supported")]
pub(super) struct UnsupportedDestinationError {
    position: usize,
}

pub(super) struct AlertingInput<'value> {
    pub(super) alerting: Option<&'value [String]>,
    pub(super) alerting_threshold: Option<f64>,
    pub(super) alert_types: Option<&'value JsonValue>,
    pub(super) alerting_args: Option<&'value JsonValue>,
    pub(super) alert_to_webhook_url: Option<&'value JsonValue>,
    pub(super) alert_type_config: Option<&'value JsonValue>,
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

pub(super) fn apply_converted(
    logging: &ProxyLogging,
    converted: Converted,
) -> Result<(), AlertingError> {
    for warning in converted.unsupported {
        tracing::error!("[Non-Blocking Error] {warning}");
    }
    values::update_values(logging, converted.update)
        .map_err(|source| AlertingError::Apply { source })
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
    let JsonValue::Object(fields) = raw else {
        return RawAlertingArgs::deserialize(raw)
            .map(Some)
            .map_err(|source| AlertingError::Parse {
                field: "alerting_args",
                source,
            });
    };
    let replacements: Vec<Option<JsonValue>> = fields
        .iter()
        .map(|(key, value)| normalized_args_value(key, value))
        .collect();
    let entries = fields
        .iter()
        .zip(&replacements)
        .map(|((key, value), replacement)| (key.as_str(), replacement.as_ref().unwrap_or(value)));
    RawAlertingArgs::deserialize(MapDeserializer::<_, serde_json::Error>::new(entries))
        .map(Some)
        .map_err(|source| AlertingError::Parse {
            field: "alerting_args",
            source,
        })
}

fn normalized_args_value(key: &str, value: &JsonValue) -> Option<JsonValue> {
    let JsonValue::Number(number) = value else {
        return None;
    };
    if key == "log_to_console" {
        return None;
    }
    let text = if is_money_field(key) {
        number.to_string()
    } else {
        number
            .as_f64()
            .map_or_else(|| number.to_string(), |rounded| rounded.to_string())
    };
    Some(JsonValue::String(text))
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
    for (index, name) in names.iter().enumerate() {
        match destination(name) {
            Some(parsed) => supported.push(parsed),
            None => unsupported.push(UnsupportedDestinationError {
                position: index.saturating_add(1),
            }),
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
