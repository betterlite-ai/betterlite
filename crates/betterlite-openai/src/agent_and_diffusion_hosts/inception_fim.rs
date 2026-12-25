use betterlite_config::sections::agent_host_settings::Settings;
use indexmap::IndexMap;
use serde_json::Value;

use super::inception_provider_info;
use crate::openai_base_config::Object;
use crate::text_completion_transport::call::TextCompletionRequest;

mod tests;

pub const SUPPORTED_PARAMS: &[&str] = &[
    "suffix",
    "max_tokens",
    "max_completion_tokens",
    "top_p",
    "frequency_penalty",
    "presence_penalty",
    "stop",
    "stream",
    "stream_options",
];

#[derive(Debug, thiserror::Error)]
pub enum FimBaseError {
    #[error("{name} must be a string: {source}")]
    NotText {
        name: &'static str,
        source: serde_json::Error,
    },
}

pub struct InceptionTextCompletionConfig;

impl InceptionTextCompletionConfig {
    // the loop runs in input order, so a later spelling of the limit wins, and unsupported options are skipped
    pub fn map_params(non_default: &IndexMap<String, Value>, existing: &mut Object) {
        for (name, value) in non_default {
            if name == "max_completion_tokens" {
                existing.insert("max_tokens".to_owned(), value.clone());
                continue;
            }
            if SUPPORTED_PARAMS.contains(&name.as_str()) {
                existing.insert(name.clone(), value.clone());
            }
        }
    }
}

// main.py's text-completion-inception branch: the passed base gets /fim, and the server key goes only to its own base or beside a passed key
pub fn resolve(
    request: &mut TextCompletionRequest,
    settings: &Settings,
) -> Result<(), FimBaseError> {
    let mut selected = request.api_base.clone();
    for name in ["api_base", "base_url"] {
        if selected.as_ref().is_none_or(String::is_empty) {
            selected = request
                .optional_params
                .remove(name)
                .map(serde_json::from_value::<Option<String>>)
                .transpose()
                .map_err(|source| FimBaseError::NotText { name, source })?
                .flatten();
        }
    }
    let (base, key) =
        inception_provider_info(selected.as_deref(), request.api_key.as_ref(), settings);
    let resolved = base.unwrap_or_default();
    let trimmed = resolved.trim_end_matches('/');
    request.api_base = Some(if trimmed.ends_with("/fim") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/fim")
    });
    request.api_key = key;
    let input: IndexMap<String, Value> = request
        .optional_params
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut mapped = Object::new();
    InceptionTextCompletionConfig::map_params(&input, &mut mapped);
    request.optional_params.remove("max_completion_tokens");
    request.optional_params.extend(mapped);
    Ok(())
}
