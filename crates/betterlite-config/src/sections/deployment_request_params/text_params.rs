use indexmap::IndexMap;

use super::RawParams;
use super::convert::{flag_param, modalities, parse_seed, resolved_scalar};
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::settings::JsonValue;

mod tests;

// the text completion options a deployment sets beneath the caller's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextDefaults {
    pub best_of: Option<i64>,
    pub echo: Option<bool>,
    pub allowed_openai_params: Option<Vec<String>>,
}

impl TextDefaults {
    pub(super) fn from_raw<L>(
        raw: &mut RawParams,
        prefix: &str,
        lookup: &L,
    ) -> Result<Self, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let path = |key: &str| format!("{prefix}.{key}");
        let best_of = resolved_scalar(raw.best_of.take(), &path("best_of"), lookup, parse_seed)?;
        let allowed = raw.allowed_openai_params.take();
        Ok(Self {
            best_of,
            echo: flag_param(raw.echo.take(), &path("echo"), lookup)?,
            allowed_openai_params: modalities(allowed, &path("allowed_openai_params"))?,
        })
    }

    // router.py spreads the deployment's litellm_params beneath the caller's kwargs, so a caller value wins, false and [] included
    pub fn fill(&self, kwargs: &mut IndexMap<String, JsonValue>) {
        let allowed = self.allowed_openai_params.clone().map(JsonValue::from);
        let configured = [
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
