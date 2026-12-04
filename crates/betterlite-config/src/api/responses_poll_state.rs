use std::fmt;
use std::marker::PhantomData;

use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, MapAccess, Visitor};

use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};
use crate::sections::Section;

mod tests;

pub const POLLING_VIA_CACHE_PATH: &str =
    "litellm_settings.responses.background_mode.polling_via_cache";
pub const NATIVE_BACKGROUND_MODE_PATH: &str =
    "litellm_settings.responses.background_mode.native_background_mode";
pub const TTL_PATH: &str = "litellm_settings.responses.background_mode.ttl";
pub const DEFAULT_POLLING_TTL: i64 = 3600;

type SelectorResult = Result<PollingSelector, ConfigError>;
type ProviderNames = Result<Vec<String>, ConfigError>;
type TtlSeconds = Result<i64, ConfigError>;

pub type Settings = PollingSettings;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PollingSelector {
    #[default]
    Disabled,
    All,
    Providers(Vec<String>),
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollingSettings {
    pub polling_via_cache: PollingSelector,
    pub native_background_mode: Vec<String>,
    pub ttl: i64,
}

impl Default for PollingSettings {
    fn default() -> Self {
        Self {
            polling_via_cache: PollingSelector::Disabled,
            native_background_mode: Vec::new(),
            ttl: DEFAULT_POLLING_TTL,
        }
    }
}

// the proxy's startup branch reads exactly these three keys through the loader's own YAML decoding
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default, deserialize_with = "deserialize_null_to_default")]
    litellm_settings: RawSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    #[serde(default, deserialize_with = "deserialize_null_to_default")]
    responses: RawResponses,
}

#[derive(Debug, Default, Deserialize)]
struct RawResponses {
    #[serde(default, deserialize_with = "deserialize_null_to_default")]
    background_mode: RawBackgroundMode,
}

// a null nested section takes its default without an Option wrapper, which serde_ignored renders as "?"
fn deserialize_null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    struct NullToDefault<T>(PhantomData<T>);

    impl<'de, T> Visitor<'de> for NullToDefault<T>
    where
        T: Deserialize<'de> + Default,
    {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a mapping or null")
        }

        // T::default() and Default::default() are the same value, so the replacement cannot change behavior
        #[cfg_attr(test, mutants::skip)]
        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(T::default())
        }

        fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_any(NullToDefault(PhantomData))
}

#[derive(Debug, Default, Deserialize)]
struct RawBackgroundMode {
    polling_via_cache: Option<Json>,
    native_background_mode: Option<Json>,
    ttl: Option<RawNumber>,
}

pub fn loads_polling_settings(
    source: &str,
    environment: &dyn EnvironmentLookup,
) -> Result<PollingSettings, ConfigError> {
    let (raw, _ignored) = parse_view::<Raw>(source)?;
    raw.settings(environment)
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        self.settings(lookup)
    }
}

impl Raw {
    fn settings(self, environment: &dyn EnvironmentLookup) -> Result<Settings, ConfigError> {
        let mode = self.litellm_settings.responses.background_mode;
        Ok(PollingSettings {
            polling_via_cache: selector(mode.polling_via_cache, environment)?,
            native_background_mode: native_background_mode(
                mode.native_background_mode,
                environment,
            )?,
            ttl: ttl(mode.ttl, environment)?,
        })
    }
}

// false, true and numbers are YAML scalars the source accepts; only "all" and provider lists select
fn selector(raw: Option<Json>, lookup: &dyn EnvironmentLookup) -> SelectorResult {
    match raw {
        None | Some(Json::Null | Json::Bool(false)) => Ok(PollingSelector::Disabled),
        Some(Json::Bool(true) | Json::Number(_)) => Ok(PollingSelector::Unrecognized),
        Some(Json::Text(text)) => selector_text(text, lookup),
        Some(Json::List(items)) => {
            resolve_list(&items, POLLING_VIA_CACHE_PATH, lookup).map(PollingSelector::Providers)
        }
        Some(value @ Json::Object(_)) => Err(invalid_scalar(POLLING_VIA_CACHE_PATH, &value)),
    }
}

fn selector_text(text: String, lookup: &dyn EnvironmentLookup) -> SelectorResult {
    let resolved = resolve_string(text, POLLING_VIA_CACHE_PATH, lookup)?;
    Ok(match resolved.as_str() {
        "" => PollingSelector::Disabled,
        "all" => PollingSelector::All,
        _ => PollingSelector::Unrecognized,
    })
}

fn native_background_mode(raw: Option<Json>, lookup: &dyn EnvironmentLookup) -> ProviderNames {
    match raw {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(Json::List(items)) => resolve_list(&items, NATIVE_BACKGROUND_MODE_PATH, lookup),
        Some(value) => Err(invalid_scalar(NATIVE_BACKGROUND_MODE_PATH, &value)),
    }
}

fn resolve_list(items: &[Json], path: &str, lookup: &dyn EnvironmentLookup) -> ProviderNames {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        let Json::Text(text) = item else {
            return Err(invalid_scalar(path, item));
        };
        values.push(resolve_string(text.clone(), path, lookup)?);
    }
    Ok(values)
}

// a fractional ttl stays an invalid scalar, which resolve_number would report as an invalid integer
fn ttl(raw: Option<RawNumber>, lookup: &dyn EnvironmentLookup) -> TtlSeconds {
    if matches!(raw, Some(RawNumber::Float(_))) {
        return Err(invalid_scalar(TTL_PATH, &Json::Null));
    }
    Ok(resolve_number(raw, TTL_PATH, lookup, parse_ttl)?.unwrap_or(DEFAULT_POLLING_TTL))
}

fn parse_ttl(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

fn invalid_scalar(path: &str, value: &Json) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: matches!(value, Json::Bool(true)),
    }
}
