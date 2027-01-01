use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::openai;
use betterlite_openai::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::reasoning_models::{ReasoningPolicy, select_policy};
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::call_setup::RequestMap;

use super::error::ProviderStepError;
use crate::routes::chat::streaming::ChatCalls;

// Only these parameters have value-dependent rules. The SDK handles tools, messages and provider extras.
const REASONING_FIELDS: [&str; 7] = [
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "reasoning_effort",
    "logprobs",
    "top_logprobs",
    "top_p",
];

pub(super) async fn map_reasoning_params(
    deployment: &ChatDeployment,
    model: &str,
    request: &mut RequestMap,
    calls: &ChatCalls,
) -> Result<(), ProviderStepError> {
    if !REASONING_FIELDS
        .iter()
        .any(|name| request.contains_key(*name))
    {
        return Ok(());
    }
    let snapshot = calls.completion.model_cost.load();
    let sets = calls
        .completion
        .catalog
        .get(&snapshot, CompletionCatalog::grown);
    let catalog = model_catalog(model, &sets);
    if matches!(
        select_policy(model, &catalog),
        ReasoningPolicy::Base | ReasoningPolicy::Audio
    ) {
        return Ok(());
    }
    let config = Reasoning {
        model,
        flags: Capabilities::live(&snapshot, &calls.anthropic.catalog_keys),
        catalog,
    };
    let drops: Option<Vec<String>> =
        serde_json::from_slice(&serde_json::to_vec(&request.get("additional_drop_params"))?)?;
    let paths = drops.as_deref().unwrap_or_default();
    // A regenerated top-level limit must not exempt a conflicting extra_body entry from the original drops.
    if let Some(Json::Object(extra)) = request.get_mut("extra_body") {
        extra.retain(|name, _| !paths.contains(name));
    }
    let mut fields = reasoning_request(request, paths)?;
    // The bridge validates the flat names first and excludes regenerated fields from the remaining drops.
    openai::prepare(&mut fields, deployment, &config, paths, |_| None).await?;
    let mut mapped: RequestMap = serde_json::from_slice(&serde_json::to_vec(&fields)?)?;
    mapped.retain(|key, _| {
        REASONING_FIELDS.contains(&key.as_str()) || key == "additional_drop_params"
    });
    request.extend(mapped);
    Ok(())
}

// ChatExecutor starts with empty model sets. O-series detection needs just this entry from the live catalog.
fn model_catalog(model: &str, sets: &CompletionCatalog) -> CatalogCapabilities {
    let name = model.rsplit('/').next().unwrap_or(model);
    CatalogCapabilities {
        chat_models: sets.chat_models.get(name).cloned().into_iter().collect(),
        text_models: sets.text_models.get(name).cloned().into_iter().collect(),
    }
}

fn reasoning_request(
    request: &mut RequestMap,
    drops: &[String],
) -> serde_json::Result<ChatRequest> {
    let mut fields = RequestMap::new();
    for name in REASONING_FIELDS {
        // The SDK bridge reads the original argument even when its optional parameter is dropped.
        if name == "reasoning_effort" && drops.iter().any(|drop| drop == name) {
            continue;
        }
        if let Some(value) = request.shift_remove(name) {
            fields.insert(name.to_owned(), value);
        }
    }
    if let Some(Json::Object(effort)) = fields.get("reasoning_effort")
        && let Some(level) = effort.get("effort")
    {
        fields.insert("reasoning_effort".to_owned(), level.clone());
    }
    for key in ["allowed_openai_params", "base_model"] {
        if let Some(value) = request.get(key) {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(drop) = normalize_drop_params(request.get("drop_params")) {
        fields.insert("drop_params".to_owned(), Json::Bool(drop));
    }
    fields.insert("messages".to_owned(), Json::List(Vec::new()));
    serde_json::from_slice(&serde_json::to_vec(&fields)?)
}
