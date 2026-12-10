use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::Section;

mod tests;

const ENV_MARKER: &str = "os.environ/";
const STORE_MODEL_IN_DB: &str = "STORE_MODEL_IN_DB";
const STORE_MODEL_IN_DB_PATH: &str = "general_settings.store_model_in_db";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    general_settings: General,
}

#[derive(Debug, Default, Deserialize)]
struct General {
    #[serde(default)]
    store_model_in_db: Option<StorageFlag>,
}

// LiteLLM resolves os.environ/ references across the whole config before it reads the flag
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StorageFlag {
    Literal(bool),
    Text(String),
}

// general_settings.store_model_in_db after the environment and os.environ references are applied
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub store_model_in_db: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings {
            store_model_in_db: effective_storage(self.general_settings.store_model_in_db, lookup)?,
        })
    }
}

// LiteLLM turns storage on from STORE_MODEL_IN_DB or the setting itself, and a null setting stays off.
fn effective_storage<L>(configured: Option<StorageFlag>, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let from_env = betterlite_env::flag(
        STORE_MODEL_IN_DB,
        &lookup.lookup(STORE_MODEL_IN_DB).unwrap_or_default(),
    )?
    .unwrap_or(false);
    let stored = match configured {
        Some(StorageFlag::Literal(flag)) => flag,
        Some(StorageFlag::Text(reference)) => referenced_storage(&reference, lookup)?,
        None => false,
    };
    Ok(from_env || stored)
}

fn referenced_storage<L>(reference: &str, lookup: &L) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(variable) = reference.strip_prefix(ENV_MARKER) else {
        return Err(ConfigError::InvalidScalar {
            path: STORE_MODEL_IN_DB_PATH.to_owned(),
            value: false,
        });
    };
    let resolved = resolve_string(reference.to_owned(), STORE_MODEL_IN_DB_PATH, lookup)?;
    Ok(betterlite_env::flag(variable, &resolved)?.unwrap_or(false))
}
