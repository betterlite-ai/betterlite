use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::{resolve_secret, resolve_string};
use crate::sections::{Section, resource_sdk_settings};
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;

const VARIABLES: &[&str] = &[
    "MARITALK_API_KEY",
    "MARITALK_API_BASE",
    "NADIR_API_BASE",
    "OVHCLOUD_API_KEY",
    "OVHCLOUD_API_BASE",
    "NEBIUS_API_KEY",
    "NEBIUS_API_BASE",
    "WANDB_API_KEY",
    "WANDB_API_BASE",
    "SAMBANOVA_API_KEY",
    "SAMBANOVA_API_BASE",
    "SAIL_API_KEY",
    "SAIL_API_BASE",
    "LLAMA_API_KEY",
    "LLAMA_API_BASE",
    "MOONSHOT_API_KEY",
    "MOONSHOT_API_BASE",
    "MORPH_API_KEY",
    "MORPH_API_BASE",
    "NOVITA_API_KEY",
    "NOVITA_API_BASE",
    "NSCALE_API_KEY",
    "NSCALE_API_BASE",
    "V0_API_KEY",
    "V0_API_BASE",
    "ZAI_API_KEY",
    "ZAI_API_BASE",
];

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: Globals,
}

#[derive(Debug, Default, Deserialize)]
struct Globals {
    // Flattening the shared settings hides unknown siblings from serde_ignored.
    api_base: Option<String>,
    api_version: Option<String>,
    api_key: Option<SecretString>,
    openai_key: Option<SecretString>,
    azure_key: Option<SecretString>,
    organization: Option<String>,
    vertex_project: Option<String>,
    vertex_location: Option<String>,
    maritalk_key: Option<SecretString>,
    ovhcloud_key: Option<SecretString>,
    headers: Option<BTreeMap<String, String>>,
    drop_params: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub common: resource_sdk_settings::Settings,
    pub maritalk_key: Option<SecretString>,
    pub ovhcloud_key: Option<SecretString>,
    pub headers: Option<BTreeMap<String, String>>,
    pub drop_params: bool,
    pub environment: BTreeMap<String, SecretString>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let globals = self.litellm_settings;
        let headers = resolve_headers(globals.headers, lookup)?;
        let environment = VARIABLES
            .iter()
            .filter_map(|name| {
                lookup
                    .lookup(name)
                    .filter(|value| !value.is_empty())
                    .map(|value| ((*name).to_owned(), SecretString::from(value)))
            })
            .collect();
        Ok(Settings {
            common: resource_sdk_settings::Raw {
                settings: resource_sdk_settings::RawSettings {
                    api_base: globals.api_base,
                    api_version: globals.api_version,
                    api_key: globals.api_key,
                    openai_key: globals.openai_key,
                    azure_key: globals.azure_key,
                    organization: globals.organization,
                    vertex_project: globals.vertex_project,
                    vertex_location: globals.vertex_location,
                },
            }
            .convert(lookup)?,
            maritalk_key: resolve_secret(
                globals.maritalk_key,
                "litellm_settings.maritalk_key",
                lookup,
            )?,
            ovhcloud_key: resolve_secret(
                globals.ovhcloud_key,
                "litellm_settings.ovhcloud_key",
                lookup,
            )?,
            headers,
            drop_params: globals.drop_params.unwrap_or(false),
            environment,
        })
    }
}

fn resolve_headers<L>(
    fields: Option<BTreeMap<String, String>>,
    lookup: &L,
) -> Result<Option<BTreeMap<String, String>>, ConfigError>
where
    L: EnvironmentLookup,
{
    fields
        .map(|headers| {
            headers
                .into_iter()
                .map(|(name, value)| {
                    let resolved = resolve_string(value, "litellm_settings.headers", lookup)?;
                    Ok((name, resolved))
                })
                .collect()
        })
        .transpose()
}
