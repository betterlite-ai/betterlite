use std::collections::BTreeMap;
use std::fmt;

use betterlite_models::savings_evidence::billed_at::decode_billed_at;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::ptu_pricing::load_ptu_cost_flag;
use crate::raw::RawNumber;
use crate::resolve::{RawFlag, parse_money, resolve_flag, resolve_number, resolve_string};
use crate::sections::Section;

pub const LITELLM_ENVIRONMENT_ENV_VAR: &str = "LITELLM_ENVIRONMENT";

mod tests;

// The model_info keys ModelInfo declares for PTU terms; the router checks their bounds, so the load only checks their types.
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
    ptu_count: Option<RawNumber>,
    cost_per_ptu_per_hour: Option<RawNumber>,
    ptu_effective_from: Option<String>,
    ptu_effective_to: Option<String>,
    db_model: Option<RawFlag>,
}

// One deployment's PTU values in ModelInfo's declared types.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PtuDeclaration {
    pub ptu_count: Option<i64>,
    pub cost_per_ptu_per_hour: Option<Decimal>,
    pub ptu_effective_from: Option<DateTime<Utc>>,
    pub ptu_effective_to: Option<DateTime<Utc>>,
    pub db_model: Option<bool>,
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
            deployments.push(declaration(index, deployment.model_info, lookup)?);
        }
        Ok(Settings {
            environment: lookup.lookup(LITELLM_ENVIRONMENT_ENV_VAR),
            deployments,
        })
    }
}

fn declaration(
    index: usize,
    info: RawInfo,
    lookup: &dyn EnvironmentLookup,
) -> Result<PtuDeclaration, ConfigError> {
    let base = format!("model_list.{index}.model_info");
    // a negative or oversized count still loads, since the router skips only that row as LiteLLM does
    let ptu_count = resolve_number(
        info.ptu_count,
        &format!("{base}.ptu_count"),
        lookup,
        |text, path| {
            text.parse::<i64>()
                .map_err(|source| ConfigError::InvalidInteger {
                    path: path.to_owned(),
                    source,
                })
        },
    )?;
    let rate_path = format!("{base}.cost_per_ptu_per_hour");
    Ok(PtuDeclaration {
        ptu_count,
        cost_per_ptu_per_hour: resolve_number(
            info.cost_per_ptu_per_hour,
            &rate_path,
            lookup,
            parse_money,
        )?,
        ptu_effective_from: instant(
            info.ptu_effective_from,
            &format!("{base}.ptu_effective_from"),
            lookup,
        )?,
        ptu_effective_to: instant(
            info.ptu_effective_to,
            &format!("{base}.ptu_effective_to"),
            lookup,
        )?,
        db_model: resolve_flag(info.db_model, &format!("{base}.db_model"), lookup)?,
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
