pub mod error;
pub mod records;

mod tests;

use std::collections::BTreeSet;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_with::{As, DefaultOnNull};

use self::error::PolicyEngineError;
use self::records::{AttachmentRecord, PolicyRecord};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;

pub const MAX_COMPETITOR_NAMES: &str = "MAX_COMPETITOR_NAMES";
pub const COMPETITOR_TEMPERATURE: &str = "COMPETITOR_LLM_TEMPERATURE";
pub const DEFAULT_MAX_COMPETITOR_NAMES: usize = 100;
pub const DEFAULT_COMPETITOR_TEMPERATURE: f64 = 0.3_f64;

// ProxyConfig reads the top-level policies mapping and policy_attachments list; null counts as absent
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Raw {
    #[serde(deserialize_with = "As::<DefaultOnNull>::deserialize")]
    policies: IndexMap<String, PolicyRecord>,
    #[serde(deserialize_with = "As::<DefaultOnNull>::deserialize")]
    policy_attachments: Vec<AttachmentRecord>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub policies: IndexMap<String, PolicyRecord>,
    pub policy_attachments: Vec<AttachmentRecord>,
    pub max_competitor_names: usize,
    pub competitor_temperature: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            policies: IndexMap::new(),
            policy_attachments: Vec::new(),
            max_competitor_names: DEFAULT_MAX_COMPETITOR_NAMES,
            competitor_temperature: DEFAULT_COMPETITOR_TEMPERATURE,
        }
    }
}

impl Section for Raw {
    type Settings = Settings;

    fn parse(source: &str) -> Result<(Self, BTreeSet<String>), ConfigError> {
        decode_policy_settings(source.as_bytes(), Deferred)
    }

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let names_text = lookup.lookup(MAX_COMPETITOR_NAMES).unwrap_or_default();
        let max_competitor_names =
            betterlite_env::number::<usize>(MAX_COMPETITOR_NAMES, &names_text)?
                .unwrap_or(DEFAULT_MAX_COMPETITOR_NAMES);
        let temperature_text = lookup.lookup(COMPETITOR_TEMPERATURE).unwrap_or_default();
        let competitor_temperature =
            betterlite_env::number::<f64>(COMPETITOR_TEMPERATURE, &temperature_text)?
                .unwrap_or(DEFAULT_COMPETITOR_TEMPERATURE);
        Ok(Settings {
            policies: self.policies,
            policy_attachments: self.policy_attachments,
            max_competitor_names,
            competitor_temperature,
        })
    }
}

// The full loader checks ignored paths across all sections before it supplies the environment.
struct Deferred;

pub trait PolicyEnvironment {
    type Output;
    type Error: From<ConfigError>;

    fn resolve(self, raw: Raw, ignored: BTreeSet<String>) -> Result<Self::Output, Self::Error>;
}

impl PolicyEnvironment for Deferred {
    type Output = (Raw, BTreeSet<String>);
    type Error = ConfigError;

    fn resolve(self, raw: Raw, ignored: BTreeSet<String>) -> Result<Self::Output, ConfigError> {
        Ok((raw, ignored))
    }
}

impl<L: EnvironmentLookup> PolicyEnvironment for &L {
    type Output = Settings;
    type Error = PolicyEngineError;

    fn resolve(self, raw: Raw, _ignored: BTreeSet<String>) -> Result<Settings, PolicyEngineError> {
        Ok(raw.convert(self)?)
    }
}

pub fn decode_policy_settings<E>(bytes: &[u8], environment: E) -> Result<E::Output, E::Error>
where
    E: PolicyEnvironment,
{
    let mut ignored = BTreeSet::new();
    // The reader API enforces the YAML byte budget as well as the depth and alias limits.
    let raw = serde_saphyr::with_deserializer_from_reader(bytes, |deserializer| {
        serde_ignored::deserialize(deserializer, |path| {
            ignored.insert(path.to_string());
        })
    })
    .map_err(|source| ConfigError::Yaml { source })?;
    environment.resolve(raw, ignored)
}
