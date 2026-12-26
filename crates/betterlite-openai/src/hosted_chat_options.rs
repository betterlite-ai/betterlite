pub mod aiml;
pub mod baseten;
pub mod cerebras;
pub mod error;
pub mod featherless;
mod tests;
use betterlite_config::sections::openai_like_settings::Settings as OpenAiLikeSettings;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
// each class is an empty OpenAILikeChatConfig subclass, so B1425's compatible chat policy is all of its behavior
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibleChatAlias {
    Empower,
    Friendliai,
    Galadriel,
    Github,
}
impl CompatibleChatAlias {
    #[must_use]
    pub fn identity(
        self,
        settings: &OpenAiLikeSettings,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, SecretString) {
        match self {
            Self::Empower | Self::Friendliai | Self::Galadriel | Self::Github => {
                settings.resolve(api_base, api_key)
            }
        }
    }
}
// Baseten and Cerebras walk the caller's order, rename the token limit even when null, and copy supported values as given
pub fn map_renaming_token_limit(
    non_default: &IndexMap<String, Value>,
    existing: &mut IndexMap<String, Value>,
    supported: &[&str],
) {
    for (name, value) in non_default {
        match name.as_str() {
            "max_completion_tokens" => existing.insert(String::from("max_tokens"), value.clone()),
            _ if supported.contains(&name.as_str()) => existing.insert(name.clone(), value.clone()),
            _ => None,
        };
    }
}
pub(crate) fn resolved_identity(
    base: &str,
    api_key: Option<&SecretString>,
) -> (String, Option<SecretString>) {
    let key = api_key
        .filter(|key| !key.expose_secret().is_empty())
        .cloned();
    (base.to_owned(), key)
}
