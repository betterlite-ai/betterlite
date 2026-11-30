use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_money, resolve_number, resolve_string};
use crate::sections::Section;

#[path = "key_create/tests.rs"]
mod tests;

const KEY: &str = "litellm_settings.default_key_generate_params";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlm,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlm {
    #[serde(rename = "default_key_generate_params")]
    defaults: Option<RawDefaults>,
}

// The keys the generate helper reads from litellm.default_key_generate_params; LiteLLM ignores any other.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawDefaults {
    max_budget: Option<RawNumber>,
    user_id: Option<RawText>,
    team_id: Option<RawText>,
    max_parallel_requests: Option<RawNumber>,
    tpm_limit: Option<RawNumber>,
    rpm_limit: Option<RawNumber>,
    budget_duration: Option<RawText>,
    duration: Option<RawText>,
    models: Option<Vec<JsonData>>,
    metadata: Option<BTreeMap<String, JsonData>>,
    object_permission: Option<BTreeMap<String, JsonData>>,
}

// The two duration fields and the two ids are declared str, so a number is a wrong type rather than a coerced value.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawText {
    Text(String),
    Other(IgnoredAny),
}

impl RawText {
    fn resolve<L>(self, field: &str, lookup: &L) -> Result<String, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let path = format!("{KEY}.{field}");
        match self {
            Self::Text(found) => resolve_string(found, &path, lookup),
            Self::Other(_) => Err(ConfigError::InvalidScalar { path, value: false }),
        }
    }
}

// proxy/__init__.py default_key_generate_params, in the request field order the defaults loop reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DefaultKeyGenerateParams {
    #[serde(default)]
    pub max_budget: Option<Decimal>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub max_parallel_requests: Option<i64>,
    #[serde(default)]
    pub tpm_limit: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<i64>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<JsonData>>,
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    pub object_permission: Option<BTreeMap<String, JsonData>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub default_key_generate_params: Option<DefaultKeyGenerateParams>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let Some(raw) = self.litellm_settings.defaults else {
            return Ok(Settings::default());
        };
        let params = DefaultKeyGenerateParams {
            max_budget: money(raw.max_budget, "max_budget", lookup)?,
            user_id: text(raw.user_id, "user_id", lookup)?,
            team_id: text(raw.team_id, "team_id", lookup)?,
            max_parallel_requests: count(
                raw.max_parallel_requests,
                "max_parallel_requests",
                lookup,
            )?,
            tpm_limit: count(raw.tpm_limit, "tpm_limit", lookup)?,
            rpm_limit: count(raw.rpm_limit, "rpm_limit", lookup)?,
            budget_duration: text(raw.budget_duration, "budget_duration", lookup)?,
            duration: text(raw.duration, "duration", lookup)?,
            models: raw.models,
            metadata: raw.metadata,
            object_permission: raw.object_permission,
        };
        Ok(Settings {
            default_key_generate_params: Some(params),
        })
    }
}

fn text<L>(value: Option<RawText>, field: &str, lookup: &L) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    value.map(|found| found.resolve(field, lookup)).transpose()
}

fn money<L>(
    value: Option<RawNumber>,
    field: &str,
    lookup: &L,
) -> Result<Option<Decimal>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(value, &format!("{KEY}.{field}"), lookup, parse_money)
}

fn count<L>(value: Option<RawNumber>, field: &str, lookup: &L) -> Result<Option<i64>, ConfigError>
where
    L: EnvironmentLookup,
{
    resolve_number(value, &format!("{KEY}.{field}"), lookup, parse_i64)
}

fn parse_i64(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}
