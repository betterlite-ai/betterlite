use std::collections::BTreeMap;

use betterlite_env::{EnvError, flag, number};
use betterlite_models::decisions::Json;
use betterlite_models::lookup::info::{PtuBounds, validated_ptu};
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::SecretValue;
use chrono::{DateTime, SecondsFormat::AutoSi, Utc};
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, de::IgnoredAny};
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

type EnvLookup<'call> = &'call dyn Fn(&str) -> Option<String>;
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: RawInfo,
}
#[derive(Debug, Clone, Default, Deserialize)]
struct RawInfo {
    ptu_count: Option<RawField<u32>>,
    cost_per_ptu_per_hour: Option<RawField<Decimal>>,
    ptu_effective_from: Option<RawField<String>>,
    ptu_effective_to: Option<RawField<String>>,
    db_model: Option<RawField<bool>>,
}
// Text is tried before Value because Decimal's Deserialize also reads strings.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawField<T> {
    Text(String),
    Value(T),
    Other(IgnoredAny),
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Deployment {
    pub ptu_count: Option<u32>,
    pub cost_per_ptu_per_hour: Option<Decimal>,
    pub ptu_effective_from: Option<DateTime<Utc>>,
    pub ptu_effective_to: Option<DateTime<Utc>>,
    pub db_model: Option<bool>,
}
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    pub flag_environment: BTreeMap<String, String>,
    pub deployments: Vec<Deployment>,
    raw: Vec<RawDeployment>,
}
#[derive(Debug, Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
}
impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        // Only the names the flag reads go into its map, since the loader's lookup answers one name at a time.
        let mut environment = BTreeMap::new();
        for name in [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR] {
            if let Some(value) = lookup.lookup(name) {
                environment.insert(name.to_owned(), value);
            }
        }
        let environment_name = environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned();
        let deployments = self
            .model_list
            .iter()
            .enumerate()
            .map(|(index, deployment)| deployment.resolve(index, &|name| lookup.lookup(name)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Settings {
            environment: environment_name,
            flag_environment: environment,
            deployments,
            raw: self.model_list,
        })
    }
}
impl Settings {
    #[must_use]
    pub fn resolve_with(
        &self,
        secrets: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Vec<Option<Deployment>> {
        let lookup =
            |name: &str| match secrets.get_secret(environment, &format!("os.environ/{name}"), None)
            {
                Ok(Some(SecretValue::Text(text))) => Some(text.expose_secret().to_owned()),
                Ok(Some(SecretValue::Bool(value))) => Some(value.to_string()),
                Ok(None) | Err(_) => None,
            };
        self.raw
            .iter()
            .enumerate()
            .map(|(index, raw)| raw.resolve(index, &lookup).ok())
            .collect()
    }
}
impl Deployment {
    #[must_use]
    pub fn bounds_valid(&self) -> bool {
        validated_ptu(&PtuBounds {
            ptu_count: self.ptu_count.map(i64::from),
            cost_per_ptu_per_hour: self.cost_per_ptu_per_hour,
            ptu_effective_from: self.ptu_effective_from,
            ptu_effective_to: self.ptu_effective_to,
        })
        .is_ok()
    }
    #[must_use]
    pub fn entry_fields(&self) -> Vec<(&'static str, Json)> {
        let rate = self.cost_per_ptu_per_hour.as_ref().map(|hourly| {
            let text = hourly.to_string();
            let value = text
                .parse::<Number>()
                .map_or_else(|_| Json::Text(text), Json::Number);
            ("cost_per_ptu_per_hour", value)
        });
        let stamps = [
            ("ptu_effective_from", self.ptu_effective_from),
            ("ptu_effective_to", self.ptu_effective_to),
        ]
        .map(|(name, bound)| {
            bound.map(|stamp| (name, Json::Text(stamp.to_rfc3339_opts(AutoSi, true))))
        });
        self.ptu_count
            .map(|count| ("ptu_count", Json::Number(Number::from(count))))
            .into_iter()
            .chain(rate)
            .chain(stamps.into_iter().flatten())
            .chain(self.db_model.map(|flag| ("db_model", Json::Bool(flag))))
            .collect()
    }
}
impl RawDeployment {
    fn resolve(&self, index: usize, env: EnvLookup<'_>) -> Result<Deployment, ConfigError> {
        let info = &self.model_info;
        let at = |name: &str| format!("model_list.{index}.model_info.{name}");
        let rate = &info.cost_per_ptu_per_hour;
        let rate_at = at("cost_per_ptu_per_hour");
        Ok(Deployment {
            ptu_count: field(&info.ptu_count, &at("ptu_count"), env, number::<u32>)?,
            cost_per_ptu_per_hour: field(rate, &rate_at, env, number::<Decimal>)?,
            ptu_effective_from: instant(&info.ptu_effective_from, &at("ptu_effective_from"), env)?,
            ptu_effective_to: instant(&info.ptu_effective_to, &at("ptu_effective_to"), env)?,
            db_model: field(&info.db_model, &at("db_model"), env, flag)?,
        })
    }
}
fn field<T: Clone>(
    value: &Option<RawField<T>>,
    path: &str,
    env: EnvLookup<'_>,
    parse: fn(&str, &str) -> Result<Option<T>, EnvError>,
) -> Result<Option<T>, ConfigError> {
    let variable = match value {
        None => return Ok(None),
        Some(RawField::Value(inner)) => return Ok(Some(inner.clone())),
        Some(RawField::Text(text)) => text
            .strip_prefix("os.environ/")
            .ok_or_else(|| invalid_scalar(path))?,
        Some(RawField::Other(_)) => return Err(invalid_scalar(path)),
    };
    env(variable).map_or(Ok(None), |resolved| {
        parse(variable, &resolved).map_err(ConfigError::from)
    })
}
fn instant(
    value: &Option<RawField<String>>,
    path: &str,
    env: EnvLookup<'_>,
) -> Result<Option<DateTime<Utc>>, ConfigError> {
    let text = match value {
        None => return Ok(None),
        Some(RawField::Text(source)) => source,
        Some(RawField::Value(_) | RawField::Other(_)) => return Err(invalid_scalar(path)),
    };
    match text.strip_prefix("os.environ/") {
        None => decode_billed_at(text)
            .map(Some)
            .ok_or_else(|| invalid_scalar(path)),
        Some(variable) => match env(variable) {
            None => Ok(None),
            Some(resolved) if resolved.trim().is_empty() => Ok(None),
            Some(resolved) => decode_billed_at(resolved.trim())
                .map(Some)
                .ok_or_else(|| invalid_scalar(path)),
        },
    }
}
fn invalid_scalar(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
