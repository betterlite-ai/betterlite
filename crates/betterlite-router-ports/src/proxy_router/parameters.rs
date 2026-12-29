use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::entry::ModelFields;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::price_fields::PriceFields;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;

use super::Memberships;

// The bare-name branches of get_llm_provider run in this order even across catalog generations.
const INFERENCE: &[(Set, &str)] = &[
    (Set::OpenAiChatCompletion, "openai"),
    (Set::OpenAiTextCompletion, "text-completion-openai"),
    (Set::Anthropic, "anthropic"),
    (Set::Cohere, "cohere"),
    (Set::CohereChat, "cohere_chat"),
    (Set::Openrouter, "openrouter"),
    (Set::VertexChat, "vertex_ai-chat-models"),
    (Set::VertexCodeChat, "vertex_ai-code-chat-models"),
    (Set::VertexLanguage, "vertex_ai-language-models"),
    (Set::VertexText, "vertex_ai-text-models"),
    (Set::VertexCodeText, "vertex_ai-code-text-models"),
    (Set::VertexEmbedding, "vertex_ai-embedding-models"),
    (Set::VertexVision, "vertex_ai-vision-models"),
    (Set::VertexAiImage, "vertex_ai-image-models"),
    (Set::VertexAiVideo, "vertex_ai-video-models"),
    (Set::Ai21, "ai21"),
    (Set::Ai21Chat, "ai21"),
    (Set::AlephAlpha, "aleph_alpha"),
    (Set::NlpCloud, "nlp_cloud"),
    (Set::Bedrock, "bedrock"),
    (Set::BedrockConverse, "bedrock_converse"),
    (Set::Watsonx, "watsonx"),
    (Set::Empower, "empower"),
    (Set::GradientAi, "gradient_ai"),
];

pub(super) fn explicit(model: &str) -> bool {
    model
        .split_once('/')
        .is_some_and(|(prefix, _)| prefix.parse::<ProviderId>().is_ok())
}

pub(super) fn refresh_name(catalog: &mut ModelCatalog, sets: &Memberships, model: &str) {
    if explicit(model) {
        return;
    }
    let current = catalog.entries.get(model);
    for &(set, provider) in INFERENCE {
        if current.is_some_and(|row| row.fields.metadata.litellm_provider == provider) {
            break;
        }
        if sets.get(&set).is_some_and(|names| names.contains(model)) {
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
        if !cohere && catalog.metadata(name) == row {
            continue;
        }
        let canonical = row.map_or(name.as_str(), |model| model.model);
        let target = targets.entry((canonical, cohere)).or_insert_with(|| {
            let mut key = format!("cohere_chat/{index}");
            while catalog.entries.contains_key(&key) {
                index = index.saturating_add(1);
                key = format!("cohere_chat/{index}");
            }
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
    for &(set, provider) in INFERENCE.iter().rev() {
        for name in history.get(&set).into_iter().flatten() {
            hint(&mut catalog, name, provider);
        }
    }
    if let Some(keys) = history.get(&Set::MistralChat) {
        for key in keys.iter().filter(|key| key.starts_with("mistral/")) {
            hint(&mut catalog, key, "mistral");
        }
    }
    prefix_members(&mut catalog, source, history);
    catalog
}
