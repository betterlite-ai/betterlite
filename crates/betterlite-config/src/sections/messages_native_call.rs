use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::JsonValue;

mod tests;

const SELECTION_PATH: &str = "litellm_settings.use_chat_completions_url_for_anthropic_messages";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    litellm_settings: RawLiteLlmSettings,
}

#[derive(Debug, Default, Deserialize)]
struct RawLiteLlmSettings {
    #[serde(default, rename = "use_chat_completions_url_for_anthropic_messages")]
    use_chat_completions_url_for_anthropic_messages: Option<JsonValue>,
}

// litellm.use_chat_completions_url_for_anthropic_messages: the opt-out that sends OpenAI requests to chat/completions
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub use_chat_completions_url_for_anthropic_messages: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let use_chat_completions_url_for_anthropic_messages = match self
            .litellm_settings
            .use_chat_completions_url_for_anthropic_messages
        {
            None | Some(JsonValue::Null) => false,
            Some(JsonValue::Bool(value)) => value,
            Some(
                JsonValue::String(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            ) => {
                return Err(ConfigError::InvalidScalar {
                    path: SELECTION_PATH.to_owned(),
                    value: false,
                });
            }
        };
        Ok(Settings {
            use_chat_completions_url_for_anthropic_messages,
        })
    }
}
