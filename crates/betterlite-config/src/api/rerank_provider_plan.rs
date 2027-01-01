use crate::loader::{ConfigError, EnvironmentLookup, parse_view};
use crate::resolve::{resolve_secret, resolve_string};
use betterlite_models::call_helpers::drop_params::drop_params_env_flag;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
mod tests;
pub type Headers = BTreeMap<String, String>;
// The rerank dispatcher reads litellm_settings through this view; every other section keeps its own view.
#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawSettings,
}
#[derive(Debug, Default, Deserialize)]
struct RawSettings {
    api_key: Option<SecretString>,
    api_base: Option<String>,
    #[serde(default)]
    headers: Headers,
    togetherai_api_key: Option<SecretString>,
    drop_params: Option<bool>,
}
#[derive(Debug, Clone, Default)]
pub struct RerankSettings {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub headers: Option<Headers>,
    pub togetherai_api_key: Option<SecretString>,
    pub drop_params: bool,
}
// The settings litellm_settings holds for rerank, read through the same YAML decoding the config loader uses.
pub fn loads_rerank_settings(
    source: &str,
    environment: &dyn EnvironmentLookup,
) -> Result<RerankSettings, ConfigError> {
    let (raw, _ignored) = parse_view::<Raw>(source)?;
    raw.convert(environment)
}
impl Raw {
    fn convert(self, lookup: &dyn EnvironmentLookup) -> Result<RerankSettings, ConfigError> {
        let settings = self.litellm_settings;
        let mut headers = Headers::new();
        for (name, value) in settings.headers {
            let resolved = resolve_string(value, "litellm_settings.headers", lookup)?;
            headers.insert(name, resolved);
        }
        let environment_flag =
            drop_params_env_flag(lookup.lookup("LITELLM_DROP_PARAMS").as_deref());
        if environment_flag.warned {
            tracing::warn!("LITELLM_DROP_PARAMS is not a flag value, treating it as on");
        }
        Ok(RerankSettings {
            api_base: match settings.api_base {
                Some(text) => Some(resolve_string(text, "litellm_settings.api_base", lookup)?),
                None => None,
            }
            .filter(|value| !value.is_empty()),
            api_key: resolve_secret(settings.api_key, "litellm_settings.api_key", lookup)?
                .filter(|value| !value.expose_secret().is_empty()),
            headers: (!headers.is_empty()).then_some(headers),
            togetherai_api_key: resolve_secret(
                settings.togetherai_api_key,
                "litellm_settings.togetherai_api_key",
                lookup,
            )?
            .filter(|value| !value.expose_secret().is_empty()),
            drop_params: settings.drop_params.unwrap_or(environment_flag.enabled),
        })
    }
}
