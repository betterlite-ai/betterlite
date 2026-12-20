use std::collections::BTreeMap;

use betterlite_env::{EnvError, flag, number};
use betterlite_models::decisions::Json;
use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use chrono::{DateTime, SecondsFormat, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Number;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: RawInfo,
}

#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    ptu_count: Option<RawField<u32>>,
    cost_per_ptu_per_hour: Option<RawField<Decimal>>,
    ptu_effective_from: Option<RawField<String>>,
    ptu_effective_to: Option<RawField<String>>,
    db_model: Option<RawField<bool>>,
}

// Text is tried before Value because Decimal's Deserialize also reads strings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawField<T> {
    Text(String),
    Value(T),
    Other(IgnoredAny),
}

// One deployment's typed PTU fields and db_model flag, index-aligned with model_list.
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
}

#[derive(Debug, Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
}

impl Deployment {
    #[must_use]
    pub fn entry_fields(&self) -> Vec<(&'static str, Json)> {
        let mut fields = Vec::new();
        if let Some(count) = self.ptu_count {
            fields.push(("ptu_count", Json::Number(Number::from(count))));
        }
        if let Some(rate) = &self.cost_per_ptu_per_hour {
            let text = rate.to_string();
            let value = match text.parse::<Number>() {
                Ok(parsed) => Json::Number(parsed),
                Err(_source) => Json::Text(text),
            };
            fields.push(("cost_per_ptu_per_hour", value));
        }
        for (name, bound) in [
            ("ptu_effective_from", &self.ptu_effective_from),
            ("ptu_effective_to", &self.ptu_effective_to),
        ] {
            if let Some(stamp) = bound {
                let text = stamp.to_rfc3339_opts(SecondsFormat::AutoSi, true);
                fields.push((name, Json::Text(text)));
            }
        }
        if let Some(db_model) = self.db_model {
            fields.push(("db_model", Json::Bool(db_model)));
        }
        fields
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let flag_environment = [LITELLM_ENVIRONMENT_ENV_VAR, PTU_COST_ATTRIBUTION_ENV_VAR]
            .into_iter()
            .filter_map(|name| lookup.lookup(name).map(|value| (name.to_owned(), value)))
            .collect::<BTreeMap<_, _>>();
        let environment = flag_environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned();
        let deployments = self
            .model_list
            .into_iter()
            .enumerate()
            .map(|(index, deployment)| deployment.resolve(index, lookup))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Settings {
            environment,
            flag_environment,
            deployments,
        })
    }
}

impl RawDeployment {
    fn resolve<L>(self, index: usize, env: &L) -> Result<Deployment, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let info = self.model_info;
        let base = format!("model_list.{index}.model_info");
        Ok(Deployment {
            ptu_count: field(info.ptu_count, &base, "ptu_count", env, number::<u32>)?,
            cost_per_ptu_per_hour: field(
                info.cost_per_ptu_per_hour,
                &base,
                "cost_per_ptu_per_hour",
                env,
                number::<Decimal>,
            )?,
            ptu_effective_from: instant(info.ptu_effective_from, &base, "ptu_effective_from", env)?,
            ptu_effective_to: instant(info.ptu_effective_to, &base, "ptu_effective_to", env)?,
            db_model: field(info.db_model, &base, "db_model", env, flag)?,
        })
    }
}

enum RawValue<T> {
    Literal(T),
    Reference(String),
}

fn raw_value<T>(
    value: Option<RawField<T>>,
    path: &str,
) -> Result<Option<RawValue<T>>, ConfigError> {
    match value {
        None => Ok(None),
        Some(RawField::Value(inner)) => Ok(Some(RawValue::Literal(inner))),
        Some(RawField::Text(text)) => Ok(Some(RawValue::Reference(text))),
        Some(RawField::Other(_)) => Err(invalid_scalar(path)),
    }
}

fn field<L, T>(
    value: Option<RawField<T>>,
    base: &str,
    name: &str,
    env: &L,
    parse: fn(&str, &str) -> Result<Option<T>, EnvError>,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
{
    let path = format!("{base}.{name}");
    let reference = match raw_value(value, &path)? {
        None => return Ok(None),
        Some(RawValue::Literal(inner)) => return Ok(Some(inner)),
        Some(RawValue::Reference(text)) => text,
    };
    let variable = reference
        .strip_prefix("os.environ/")
        .ok_or_else(|| invalid_scalar(&path))?;
    let Some(resolved) = env.lookup(variable) else {
        return Ok(None);
    };
    Ok(parse(variable, &resolved)?)
}

fn instant<L>(
    value: Option<RawField<String>>,
    base: &str,
    name: &str,
    env: &L,
) -> Result<Option<DateTime<Utc>>, ConfigError>
where
    L: EnvironmentLookup,
{
    let path = format!("{base}.{name}");
    let source = match raw_value(value, &path)? {
        Some(RawValue::Reference(text)) => text,
        Some(RawValue::Literal(_)) => return Err(invalid_scalar(&path)),
        None => return Ok(None),
    };
    let Some(variable) = source.strip_prefix("os.environ/") else {
        return decode_billed_at(&source)
            .map(Some)
            .ok_or_else(|| invalid_scalar(&path));
    };
    match env.lookup(variable) {
        None => Ok(None),
        Some(resolved) if resolved.trim().is_empty() => Ok(None),
        Some(resolved) => decode_billed_at(resolved.trim())
            .map(Some)
            .ok_or_else(|| invalid_scalar(&path)),
    }
}

fn invalid_scalar(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
