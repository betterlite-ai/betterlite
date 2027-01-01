use indexmap::IndexMap;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::resolve::resolve_string;
use crate::sections::settings::JsonValue;

use super::RawParams;
use super::convert::{flag_param, modalities, parse_seed, resolved_scalar};

mod tests;

// the text completion options a deployment sets beneath the caller's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextDefaults {
    pub api_version: Option<String>,
    pub best_of: Option<i64>,
    pub echo: Option<bool>,
    pub allowed_openai_params: Option<Vec<String>>,
}

impl TextDefaults {
    pub(super) fn resolve<Lookup>(
        raw: &mut RawParams,
        prefix: &str,
        lookup: &Lookup,
    ) -> Result<Self, ConfigError>
    where
        Lookup: EnvironmentLookup,
    {
        let path = |key: &str| format!("{prefix}.{key}");
        let allowed = raw.allowed_openai_params.take();
        Ok(Self {
            api_version: raw
                .api_version
                .take()
                .map(|value| resolve_string(value, &path("api_version"), lookup))
                .transpose()?,
            best_of: resolved_scalar(raw.best_of.take(), &path("best_of"), lookup, parse_seed)?,
            echo: flag_param(raw.echo.take(), &path("echo"), lookup)?,
            allowed_openai_params: modalities(allowed, &path("allowed_openai_params"))?,
        })
    }

    // router.py spreads the deployment's litellm_params beneath the caller's kwargs, so a caller value wins, false and [] included
    pub fn fill(&self, kwargs: &mut IndexMap<String, JsonValue>, provider: &str) {
        let version = match provider {
            "azure" | "azure_ai" | "azure_text" => self.api_version.clone().map(JsonValue::from),
            _ => None,
        };
        let allowed = self.allowed_openai_params.clone().map(JsonValue::from);
        let configured = [
            ("api_version", version),
            ("best_of", self.best_of.map(JsonValue::from)),
            ("echo", self.echo.map(JsonValue::Bool)),
            ("allowed_openai_params", allowed),
        ];
        for (name, value) in configured {
            if let Some(default) = value
                && kwargs.get(name).is_none_or(JsonValue::is_null)
            {
                kwargs.insert(name.to_owned(), default);
            }
        }
    }
}
