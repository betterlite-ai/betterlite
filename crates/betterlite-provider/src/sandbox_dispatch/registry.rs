use std::collections::BTreeMap;

use betterlite_models::sandbox_dispatch::SandboxToolEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;

mod tests;

const OS_ENVIRON_PREFIX: &str = "os.environ/";

#[derive(Debug, Error)]
pub enum SandboxRegistryError {
    #[error("the sandbox tool secret {reference} could not be read")]
    Secret {
        reference: String,
        #[source]
        source: SecretLookupError,
    },
}

#[derive(Debug, Clone)]
pub struct SandboxTool {
    pub provider: String,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SandboxToolRegistry {
    pub tools: BTreeMap<String, SandboxTool>,
}

impl SandboxToolRegistry {
    // the secret-reading step, kept off the caller's registry lock
    pub fn resolve_tool_entries(
        entries: &[SandboxToolEntry],
        lookup: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, SandboxTool>, SandboxRegistryError> {
        let mut tools = BTreeMap::new();
        for entry in entries {
            let SandboxToolEntry::Configured(config) = entry else {
                tracing::warn!("sandbox_tools: skipping non-dict entry");
                continue;
            };
            let Some(name) = config.name.as_deref().filter(|name| !name.is_empty()) else {
                tracing::warn!("sandbox_tools: skipping entry missing 'sandbox_tool_name'");
                continue;
            };
            let Some(provider) = config
                .provider
                .as_deref()
                .filter(|provider| !provider.is_empty())
            else {
                tracing::warn!("sandbox_tools: skipping entry missing 'sandbox_provider'");
                continue;
            };
            let api_key = resolve_value(
                config.api_key.as_ref().map(ExposeSecret::expose_secret),
                lookup,
                environment,
            )?;
            let api_base = resolve_value(config.api_base.as_deref(), lookup, environment)?
                .map(|secret| secret.expose_secret().to_owned());
            tools.insert(
                name.to_owned(),
                SandboxTool {
                    provider: provider.to_owned(),
                    api_key,
                    api_base,
                },
            );
        }
        Ok(tools)
    }

    pub fn install(&mut self, tools: BTreeMap<String, SandboxTool>) {
        self.tools = tools;
    }
}

fn resolve_value(
    raw: Option<&str>,
    lookup: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Option<SecretString>, SandboxRegistryError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    if value.starts_with(OS_ENVIRON_PREFIX) {
        return lookup
            .get_secret_str(environment, value, None)
            .map_err(|source| SandboxRegistryError::Secret {
                reference: value.to_owned(),
                source,
            });
    }
    Ok(Some(SecretString::from(value)))
}
