use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number};

const MAP_PATH: &str = "router_settings.default_litellm_params";
const TIMEOUT_PATH: &str = "router_settings.default_litellm_params.timeout";
const STREAM_TIMEOUT_PATH: &str = "router_settings.default_litellm_params.stream_timeout";

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawDefaultParams {
    timeout: Option<RawNumber>,
    stream_timeout: Option<RawNumber>,
    #[serde(flatten)]
    extra: IndexMap<String, ConfigValue>,
}

// a list or scalar where the map belongs is kept so the section can name its path
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawDefaultMap {
    Params(RawDefaultParams),
    Other(IgnoredAny),
}

pub(super) struct ResolvedDefaults {
    pub(super) timeout: Option<f64>,
    pub(super) stream_timeout: Option<f64>,
    pub(super) values: JsonObject,
}

pub(super) fn resolve(
    raw: Option<RawDefaultMap>,
    lookup: &dyn EnvironmentLookup,
) -> Result<ResolvedDefaults, ConfigError> {
    let params = match raw {
        None => RawDefaultParams::default(),
        Some(RawDefaultMap::Params(params)) => params,
        Some(RawDefaultMap::Other(_)) => {
            return Err(ConfigError::InvalidScalar {
                path: MAP_PATH.to_owned(),
                value: false,
            });
        }
    };
    let RawDefaultParams {
        timeout,
        stream_timeout,
        extra,
    } = params;
    let values = default_map(timeout.as_ref(), stream_timeout.as_ref(), extra, lookup);
    let default_timeout = resolve_number(timeout, TIMEOUT_PATH, lookup, parse_float)?;
    let default_stream_timeout =
        resolve_number(stream_timeout, STREAM_TIMEOUT_PATH, lookup, parse_float)?;
    Ok(ResolvedDefaults {
        timeout: default_timeout,
        stream_timeout: default_stream_timeout,
        values,
    })
}

fn default_map(
    timeout: Option<&RawNumber>,
    stream_timeout: Option<&RawNumber>,
    extra: IndexMap<String, ConfigValue>,
    lookup: &dyn EnvironmentLookup,
) -> JsonObject {
    let mut values = JsonObject::new();
    if let Some(number) = timeout {
        values.insert(String::from("timeout"), raw_number_json(number, lookup));
    }
    if let Some(number) = stream_timeout {
        values.insert(
            String::from("stream_timeout"),
            raw_number_json(number, lookup),
        );
    }
    for (key, value) in extra {
        values.insert(key, setting_value(&value, lookup, true));
    }
    values
}

fn raw_number_json(number: &RawNumber, lookup: &dyn EnvironmentLookup) -> Json {
    match number {
        RawNumber::Integer(integer) => Json::Number(Number::from(*integer)),
        RawNumber::Float(float) => Number::from_f64(*float).map_or(Json::Null, Json::Number),
        RawNumber::Boolean(flag) => Json::Bool(*flag),
        RawNumber::Text(text) => text_value(text, lookup, true),
    }
}

fn setting_value(value: &ConfigValue, lookup: &dyn EnvironmentLookup, in_mapping: bool) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => text_value(text, lookup, in_mapping),
        ConfigValue::List(items) => Json::List(
            items
                .iter()
                .map(|item| {
                    let item_mapping = in_mapping && matches!(item, ConfigValue::Object(_));
                    setting_value(item, lookup, item_mapping)
                })
                .collect(),
        ),
        ConfigValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), setting_value(item, lookup, in_mapping)))
                .collect(),
        ),
    }
}

fn text_value(text: &str, lookup: &dyn EnvironmentLookup, in_mapping: bool) -> Json {
    let Some(name) = text.strip_prefix("os.environ/") else {
        return Json::Text(text.to_owned());
    };
    if !in_mapping {
        return Json::Text(text.to_owned());
    }
    lookup
        .lookup(name)
        .filter(|entry| !entry.trim().is_empty())
        .map_or(Json::Null, Json::Text)
}
