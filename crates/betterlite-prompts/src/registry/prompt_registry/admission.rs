use std::collections::BTreeSet;

use betterlite_logging::registry::identity::Attribute;
use betterlite_models::decisions::Json;
use betterlite_models::generic_prompt_api::initializer::DEFAULT_TIMEOUT_SECONDS;
use betterlite_models::prompt_spec::PromptLiteLLMParams;
use indexmap::IndexMap;
use url::Url;

use super::InMemoryPromptRegistry;
use crate::registry::mutation::prompt_registry_mutation::methods::same_api_key;

// Only an opaque slot number enters the callback key, never the secret or its digest.
pub(super) fn credential_id(
    registry: &InMemoryPromptRegistry,
    params: &PromptLiteLLMParams,
) -> Option<usize> {
    if params.prompt_integration != "generic_prompt_management" {
        return None;
    }
    let secret = params.api_key.as_ref()?;
    let mut occupied = BTreeSet::new();
    for (name, registration) in &registry.registrations {
        let Some(id) = registration.credential else {
            continue;
        };
        let _inserted = occupied.insert(id);
        if let Some(other) = registry.in_memory_prompts.get(name)
            && other.litellm_params.prompt_id == params.prompt_id
            && same_api_key(Some(secret), other.litellm_params.api_key.as_ref())
        {
            return Some(id);
        }
    }
    (0..=occupied.len()).find(|id| !occupied.contains(id))
}

pub(super) fn generic_attributes(
    params: &PromptLiteLLMParams,
    attributes: &mut IndexMap<String, Attribute>,
) {
    attributes.insert(
        "ignore_prompt_manager_model".to_owned(),
        Attribute::Flag(params.ignore_model),
    );
    attributes.insert(
        "ignore_prompt_manager_optional_params".to_owned(),
        Attribute::Flag(params.ignore_optional_params),
    );
    if let Some(base) = &params.api_base
        && let Ok(endpoint) = Url::parse(base)
    {
        let origin = endpoint.origin().ascii_serialization();
        let path = endpoint.path().trim_end_matches('/');
        attributes.insert(
            "api_base".to_owned(),
            Attribute::Text(format!("{origin}{path}")),
        );
    }
    let seconds = if let Some(Json::Number(number)) = params.extra.get("timeout") {
        number.to_string()
    } else {
        DEFAULT_TIMEOUT_SECONDS.to_string()
    };
    attributes.insert("timeout".to_owned(), Attribute::Text(seconds));
}
