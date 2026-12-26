use std::collections::BTreeMap;

use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::guardrail_identity::item::{CallbackArgs, GuardrailValue};
use crate::sections::guardrail_params::environment::resolve_map;

mod tests;

type HookArgs = BTreeMap<String, GuardrailValue>;

// LiteLLM resolves os.environ/ across the whole config first; the root and callback_settings each count one level
const ENTRY_DEPTH: usize = 2;

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    callback_settings: RawEntries,
}

// only these two hook builders read their callback_settings entry; a null entry fails LiteLLM's isinstance(..., dict) check and drops
#[derive(Debug, Default, Deserialize)]
struct RawEntries {
    #[serde(default)]
    lakera_prompt_injection: Option<HookArgs>,
    #[serde(default)]
    presidio: Option<HookArgs>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub args: CallbackArgs,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let RawEntries {
            lakera_prompt_injection,
            presidio,
        } = self.callback_settings;
        let mut args = CallbackArgs::new();
        for (name, entry) in [
            ("lakera_prompt_injection", lakera_prompt_injection),
            ("presidio", presidio),
        ] {
            if let Some(values) = entry {
                args.insert(name.to_owned(), resolve_map(values, ENTRY_DEPTH, lookup));
            }
        }
        Ok(Settings { args })
    }
}
