use std::collections::BTreeMap;
use std::fmt;

use betterlite_config::sections::alert_settings::args::RawAlertingArgs;
use betterlite_config::sections::alert_settings::digest::RawAlertTypeConfig;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::REDACTED;
use betterlite_server::proxy_logging::state::{ProxyLoggingError, ProxyLoggingUpdate};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Number;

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
    if !raw.is_object() {
        return RawAlertingArgs::deserialize(raw)
            .map(Some)
            .map_err(|source| AlertingError::Parse {
                field: "alerting_args",
                source,
            });
    }
    let text =
        serde_json::to_string(&NormalizedArgs(raw)).map_err(|source| AlertingError::Parse {
            field: "alerting_args",
            source,
        })?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|source| AlertingError::Parse {
            field: "alerting_args",
            source,
        })
}

struct NormalizedArgs<'value>(&'value JsonValue);

impl Serialize for NormalizedArgs<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let JsonValue::Object(fields) = self.0 else {
            return self.0.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (key, value) in fields {
            map.serialize_entry(key, &NormalizedField { key, value })?;
        }
        map.end()
    }
}

struct NormalizedField<'value> {
    key: &'value str,
    value: &'value JsonValue,
}

impl Serialize for NormalizedField<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self.value {
            JsonValue::Number(number) if is_money_field(self.key) => {
                serializer.serialize_str(&number.to_string())
            }
            JsonValue::Number(number) if self.key == "log_to_console" => {
                number.serialize(serializer)
            }
            JsonValue::Number(number) => normalized_number(number, serializer),
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_) => self.value.serialize(serializer),
        }
    }
}

fn normalized_number<S>(number: &Number, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let text = match number.as_f64() {
        Some(rounded) => rounded.to_string(),
        None => number.to_string(),
    };
    serializer.serialize_str(&text)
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
            None => unsupported.push(UnsupportedDestinationError {
                name: redact_destination(name),
            }),
        }
    }
    (supported, unsupported)
}

fn redact_destination(name: &str) -> String {
    if name.contains("://") {
        return REDACTED.to_owned();
    }
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_or_else(
        |_| REDACTED.to_owned(),
        |redactor| redactor.redact_string(name),
    )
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
