use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_context::chat_config_selection::{foundry, tags::ChatConfigTag};
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::decisions::Json;
use betterlite_models::entry::ModelFields;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::PriceFields;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_models::resolution::inference::is_finetune_key;
use betterlite_openai::openai_base_config::{CatalogCapabilities, ModelFamily, model_family};
use betterlite_openai::reasoning_models::audio;
use betterlite_provider::api::chat_params::ChatParams;

use super::Memberships;
use super::model_info::{RouterMetadata, record::RecordTables};

// Inference order matters across reloads. Only marked providers also learn from register_model.
const INFERENCE: &[(Set, &str, bool)] = &[
    (Set::OpenAiChatCompletion, "openai", true),
    (Set::OpenAiTextCompletion, "text-completion-openai", true),
    (Set::Anthropic, "anthropic", true),
    (Set::Cohere, "cohere", true),
    (Set::CohereChat, "cohere_chat", false),
    (Set::Openrouter, "openrouter", true),
    (Set::VertexChat, "vertex_ai-chat-models", true),
    (Set::VertexCodeChat, "vertex_ai-code-chat-models", true),
    (Set::VertexLanguage, "vertex_ai-language-models", false),
    (Set::VertexText, "vertex_ai-text-models", true),
    (Set::VertexCodeText, "vertex_ai-code-text-models", true),
    (Set::VertexEmbedding, "vertex_ai-embedding-models", false),
    (Set::VertexVision, "vertex_ai-vision-models", false),
    (Set::VertexAiImage, "vertex_ai-image-models", false),
    (Set::VertexAiVideo, "vertex_ai-video-models", false),
    (Set::Ai21, "ai21", true),
    (Set::Ai21Chat, "ai21", true),
    (Set::AlephAlpha, "aleph_alpha", true),
    (Set::NlpCloud, "nlp_cloud", true),
    (Set::Bedrock, "bedrock", true),
    (Set::BedrockConverse, "bedrock_converse", false),
    (Set::Watsonx, "watsonx", false),
    (Set::Empower, "empower", false),
    (Set::GradientAi, "gradient_ai", false),
];

pub(super) fn hosted(model: &str, declared: Option<&str>) -> bool {
    let provider = declared.or_else(|| model.split_once('/').map(|(prefix, _)| prefix));
    let platforms = ["perplexity", "groq", "fireworks_ai", "together_ai"];
    provider.is_some_and(|name| platforms.contains(&name))
}

pub(super) fn refresh_name(catalog: &mut ModelCatalog, key: &str, incoming: Option<&str>) {
    let model = match incoming {
        Some("openrouter") => key.split_once('/').map_or(key, |(_, rest)| rest),
        Some(_) => key,
        None => return,
    };
    if model.starts_with("mistral/") {
        return;
    }
    release(catalog, model);
    let current = catalog.entries.get(model);
    for &(_, provider, registered) in INFERENCE {
        if current.is_some_and(|row| row.fields.metadata.litellm_provider == provider) {
            break;
        }
        if registered && Some(provider) == incoming {
            hint(catalog, model, provider);
            break;
        }
    }
}

fn hint<'map>(map: &'map mut ModelCatalog, name: &str, provider: &str) -> &'map mut CatalogEntry {
    let slot = map.entries.entry(name.to_owned());
    let entry = slot.or_insert_with(|| CatalogEntry {
        name: name.to_owned(),
        fields: ModelFields::default(),
        prices: PriceFields::default(),
    });
    provider.clone_into(&mut entry.fields.metadata.litellm_provider);
    entry
}

fn free_key(catalog: &ModelCatalog, index: &mut usize) -> String {
    let mut key = format!("cohere_chat/{index}");
    while catalog.entries.contains_key(&key) {
        *index = index.saturating_add(1);
        key = format!("cohere_chat/{index}");
    }
    key
}

// Only a synthetic prefix target sits under a key other than its name. Move it before a real name writes there.
fn release(catalog: &mut ModelCatalog, key: &str) {
    if catalog.entries.get(key).is_none_or(|row| row.name == key) {
        return;
    }
    let free = free_key(catalog, &mut 0_usize);
    let moved = Arc::<str>::from(free.as_str());
    if let Some(row) = catalog.entries.remove(key) {
        catalog.entries.insert(free, row);
    }
    for target in catalog.lookup.values_mut() {
        if **target == *key {
            *target = Arc::clone(&moved);
        }
    }
}

// Prefix checks use metadata aliases. Keep their targets separate from mutable bare-name inference.
fn prefix_members(catalog: &mut ModelCatalog, source: &ModelCatalog, history: &Memberships) {
    let chat = history.get(&Set::CohereChat);
    catalog.lookup.clone_from(&source.lookup);
    let mut targets = BTreeMap::new();
    let mut index = 0_usize;
    let aliases = chat.into_iter().flatten();
    for name in source.lookup.keys().chain(aliases) {
        let row = source.metadata(name);
        let cohere = chat.is_some_and(|names| names.contains(name));
        if !cohere && !is_finetune_key(name) && catalog.metadata(name) == row {
            continue;
        }
        let canonical = row.map_or(name.as_str(), |model| model.model);
        let target = targets.entry((canonical, cohere)).or_insert_with(|| {
            let key = free_key(catalog, &mut index);
            if let Some(original) = source.entries.get(canonical) {
                catalog.entries.insert(key.clone(), original.clone());
            }
            if cohere {
                canonical.clone_into(&mut hint(catalog, &key, "cohere_chat").name);
            }
            Arc::<str>::from(key)
        });
        catalog.lookup.insert(name.clone(), Arc::clone(target));
    }
}

pub(super) fn expanded(source: &ModelCatalog) -> ModelCatalog {
    let mut catalog = ModelCatalog::default();
    catalog.entries.clone_from(&source.entries);
    // Known provider-set labels are at most 29 bytes. Never multiply an arbitrary label by its aliases.
    for name in source.lookup.keys() {
        if let Some(row) = source.metadata(name)
            && name != row.model
            && row.provider.len() <= 32
        {
            hint(&mut catalog, name, row.provider).fields.metadata.mode = row.mode;
        }
    }
    catalog
}

pub(super) fn provider_catalog(source: &ModelCatalog, history: &Memberships) -> ModelCatalog {
    let mut catalog = expanded(source);
    catalog.generalizations =
        CatalogGeneralizations::install(source.generalizations.rules.clone()).0;
    // Keep fine-tune prices behind metadata aliases so only registered names occupy their bare inference keys.
    catalog.entries.retain(|name, row| {
        row.fields.metadata.litellm_provider != "openai" || !is_finetune_key(name)
    });
    for &(set, provider, _) in INFERENCE.iter().rev() {
        for name in history.get(&set).into_iter().flatten() {
            hint(&mut catalog, name, provider);
        }
    }
    let keys = history.get(&Set::MistralChat).into_iter().flatten();
    for key in keys.filter(|key| key.starts_with("mistral/")) {
        hint(&mut catalog, key, "mistral");
    }
    prefix_members(&mut catalog, source, history);
    catalog
}

fn openai_series(model: &str, tables: &RecordTables<'_, '_>) -> Option<Vec<String>> {
    let source = ChatParams {
        resolution: tables.resolution,
        cost_map: tables.cost_map,
    };
    source.supported(model, Some("openai"), None)
}

pub(super) fn select_params(
    effective: &str,
    model: &str,
    catalog: &CatalogCapabilities,
    tables: &RecordTables<'_, '_>,
    params: &mut Vec<Json>,
) {
    let provider = effective.split('/').next().unwrap_or(effective);
    let family = model_family(model, catalog);
    let parent = match provider {
        "azure_ai" if foundry::select_config(model) == ChatConfigTag::AzureAnthropic => return,
        "azure_ai" if family == ModelFamily::OSeries => openai_series(model, tables),
        "azure_ai" | "ragflow" | "chatgpt" | "github_copilot" if family == ModelFamily::Audio => {
            let names = audio::supported_params(model, catalog);
            Some(names.into_iter().map(str::to_owned).collect())
        }
        "openai" | "together_ai" | "groq" | "azure_ai" | "ragflow" | "chatgpt"
        | "github_copilot" => None,
        _ => return,
    };
    let tail = params.iter().position(
        |key| matches!(key, Json::Text(text) if text == "thinking" || text == "reasoning_effort"),
    );
    let end = tail.unwrap_or(params.len());
    let user = Json::Text("user".to_owned());
    if let Some(names) = parent {
        let mut selected: Vec<_> = names.into_iter().map(Json::Text).collect();
        selected.retain(|key| {
            !matches!(key, Json::Text(text) if text == "tool_choice" || text == "stop")
                || params.contains(key)
        });
        selected.extend(params.drain(end..));
        *params = selected;
    } else if catalog.is_catalog_model(model) && !params.contains(&user) {
        if provider == "openai" && matches!(family, ModelFamily::Gpt | ModelFamily::Audio) {
            params.truncate(end);
        }
        params.insert(end, user);
    }
}

// BackendSource otherwise folds the declaration into both backend names before lookup.
pub(super) fn pricing_input<'params>(
    params: &'params JsonObject,
    declared: Option<&str>,
) -> (Cow<'params, JsonObject>, RouterMetadata) {
    let mut pricing = Cow::Borrowed(params);
    let metadata = if declared.is_some()
        && let Some(Json::Text(provider)) = pricing.to_mut().shift_remove("custom_llm_provider")
    {
        RouterMetadata::Declared(provider)
    } else {
        RouterMetadata::CostMapOnly
    };
    (pricing, metadata)
}
