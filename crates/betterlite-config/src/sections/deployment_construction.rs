use std::collections::BTreeMap;
use std::fmt;

use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_with::{DisplayFromStr, serde_as};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::load_ptu_cost_flag;
use crate::raw::RawNumber;
use crate::resolve::{RawFlag, parse_money, resolve_flag, resolve_number, resolve_string};
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

// The router also loads this view from catalog rows with database metadata and parameter defaults.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    model_info: RawInfo,
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(rename = "allow_client_keepalive_override")]
    allow_keepalive_override: Option<RawFlag>,
    use_in_pass_through: Option<RawFlag>,
    #[serde(rename = "merge_reasoning_content_in_choices")]
    merge_reasoning_content: Option<RawFlag>,
}

#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    ptu_count: Option<RawNumber>,
    cost_per_ptu_per_hour: Option<RawNumber>,
    ptu_effective_from: Option<String>,
    ptu_effective_to: Option<String>,
    db_model: Option<RawFlag>,
    member_auto_router: Option<RawFlag>,
    created_at: Option<String>,
    updated_at: Option<String>,
    created_by: Option<String>,
    updated_by: Option<String>,
    output_cost_per_token: Option<String>,
    input_cost_per_character: Option<String>,
    output_cost_per_character: Option<String>,
    cache_read_input_token_cost: Option<String>,
    #[serde(rename = "cache_creation_input_token_cost")]
    cache_creation: Option<String>,
    tiered_pricing: Option<Vec<MirroredTier>>,
}

// Deployment tiers also accept the long-lived cache rate omitted by the catalog price model.
#[serde_as]
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MirroredTier {
    #[serde(rename = "input_cost_per_token")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub input_token: Option<Decimal>,
    #[serde(rename = "output_cost_per_token")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub output_token: Option<Decimal>,
    #[serde(rename = "output_cost_per_reasoning_token")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub output_reasoning_token: Option<Decimal>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub cache_read_input_token_cost: Option<Decimal>,
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub input_cost_per_query: Option<Decimal>,
    #[serde(rename = "cache_creation_input_token_cost")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub cache_create_token: Option<Decimal>,
    #[serde(rename = "cache_creation_input_token_cost_above_1hr")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub cache_creation_hour: Option<Decimal>,
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    pub range: Option<Vec<Decimal>>,
    #[serde_as(as = "Option<Vec<DisplayFromStr>>")]
    pub max_results_range: Option<Vec<Decimal>>,
}

// The quality-router view already reads model_info.input_cost_per_token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirroredPrices {
    pub output_token: Option<Decimal>,
    pub input_character: Option<Decimal>,
    pub output_character: Option<Decimal>,
    pub cache_read: Option<Decimal>,
    pub cache_creation: Option<Decimal>,
    pub tiers: Vec<MirroredTier>,
}

impl RawInfo {
    fn take_prices(
        &mut self,
        index: usize,
        lookup: &dyn EnvironmentLookup,
    ) -> Result<MirroredPrices, ConfigError> {
        let rate = |key: &str, value: Option<String>| {
            let path = format!("model_list.{index}.model_info.{key}");
            resolve_number(value.map(RawNumber::Text), &path, lookup, parse_money)
        };
        Ok(MirroredPrices {
            output_token: rate("output_cost_per_token", self.output_cost_per_token.take())?,
            input_character: rate(
                "input_cost_per_character",
                self.input_cost_per_character.take(),
            )?,
            output_character: rate(
                "output_cost_per_character",
                self.output_cost_per_character.take(),
            )?,
            cache_read: rate(
                "cache_read_input_token_cost",
                self.cache_read_input_token_cost.take(),
            )?,
            cache_creation: rate(
                "cache_creation_input_token_cost",
                self.cache_creation.take(),
            )?,
            tiers: self.tiered_pricing.take().unwrap_or_default(),
        })
    }
}

// Keep absent flags distinct from the explicit false defaults supplied by database deployments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PtuDeclaration {
    pub ptu_count: Option<i64>,
    pub cost_per_ptu_per_hour: Option<Decimal>,
    pub ptu_effective_from: Option<DateTime<Utc>>,
    pub ptu_effective_to: Option<DateTime<Utc>>,
    pub db_model: Option<bool>,
    pub member_auto_router: Option<bool>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub litellm_params: ParameterFlags,
    pub prices: MirroredPrices,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParameterFlags {
    pub allow_keepalive_override: Option<bool>,
    pub use_in_pass_through: Option<bool>,
    pub merge_reasoning_content: Option<bool>,
}

// The router reads the PTU flag when it is built, after the secret manager exists, so convert never reads it.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub environment: Option<String>,
    // index-aligned with model_list; the boot router reads the rows from the raw document, so only this section's tests read it
    pub deployments: Vec<PtuDeclaration>,
}

// What Router(...) reads while it registers deployments: the LITELLM_ENVIRONMENT name, the PTU attribution flag and the environment get_secret reads.
#[derive(Clone, Default)]
pub struct RouterConstruction {
    pub environment: Option<String>,
    pub ptu_cost_attribution: bool,
    // the map read was given, so the router's lookup resolves provider bases and keys over it and never over std::env
    pub variables: BTreeMap<String, String>,
}

impl RouterConstruction {
    // Router(...) reads both after get_config selected the manager and applied environment_variables.
    #[must_use]
    pub fn read(secrets: &SecretLookup, environment: &BTreeMap<String, String>) -> Self {
        Self {
            environment: environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned(),
            ptu_cost_attribution: load_ptu_cost_flag(secrets, environment),
            variables: environment.clone(),
        }
    }
}

// The variables hold provider keys, so Debug shows the two values read from them and never the map.
impl fmt::Debug for RouterConstruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterConstruction")
            .field("environment", &self.environment)
            .field("ptu_cost_attribution", &self.ptu_cost_attribution)
            .finish_non_exhaustive()
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let params = deployment.litellm_params;
            let flag = |value, field: &str| {
                resolve_flag(
                    value,
                    &format!("model_list.{index}.litellm_params.{field}"),
                    lookup,
                )
            };
            let flags = ParameterFlags {
                allow_keepalive_override: flag(
                    params.allow_keepalive_override,
                    "allow_client_keepalive_override",
                )?,
                use_in_pass_through: flag(params.use_in_pass_through, "use_in_pass_through")?,
                merge_reasoning_content: flag(
                    params.merge_reasoning_content,
                    "merge_reasoning_content_in_choices",
                )?,
            };
            deployments.push(declaration(index, deployment.model_info, flags, lookup)?);
        }
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
            deployments,
        })
    }
}

// A negative or oversized count still loads, since the router skips only that row.
fn parse_count(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

fn declaration(
    index: usize,
    mut info: RawInfo,
    litellm_params: ParameterFlags,
    lookup: &dyn EnvironmentLookup,
) -> Result<PtuDeclaration, ConfigError> {
    let path = |key: &str| format!("model_list.{index}.model_info.{key}");
    let flag = |value, key| resolve_flag(value, &path(key), lookup);
    let time = |value, key| instant(value, &path(key), lookup);
    let user = |value: Option<String>, key| {
        value
            .map(|name| resolve_string(name, &path(key), lookup))
            .transpose()
    };
    Ok(PtuDeclaration {
        prices: info.take_prices(index, lookup)?,
        ptu_count: resolve_number(info.ptu_count, &path("ptu_count"), lookup, parse_count)?,
        cost_per_ptu_per_hour: resolve_number(
            info.cost_per_ptu_per_hour,
            &path("cost_per_ptu_per_hour"),
            lookup,
            parse_money,
        )?,
        ptu_effective_from: time(info.ptu_effective_from, "ptu_effective_from")?,
        ptu_effective_to: time(info.ptu_effective_to, "ptu_effective_to")?,
        db_model: flag(info.db_model, "db_model")?,
        member_auto_router: flag(info.member_auto_router, "member_auto_router")?,
        created_at: time(info.created_at, "created_at")?,
        updated_at: time(info.updated_at, "updated_at")?,
        created_by: user(info.created_by, "created_by")?,
        updated_by: user(info.updated_by, "updated_by")?,
        litellm_params,
    })
}

// ModelInfo reads a PTU bound as a datetime, and LiteLLM's _as_utc decodes the text the same way the billing rows do.
fn instant(
    value: Option<String>,
    path: &str,
    lookup: &dyn EnvironmentLookup,
) -> Result<Option<DateTime<Utc>>, ConfigError> {
    let Some(text) = value else {
        return Ok(None);
    };
    let resolved = resolve_string(text, path, lookup)?;
    decode_billed_at(&resolved)
        .map(Some)
        .ok_or_else(|| ConfigError::InvalidScalar {
            path: path.to_owned(),
            value: false,
        })
}
