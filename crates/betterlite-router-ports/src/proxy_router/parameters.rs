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

pub(super) fn refresh_name(catalog: &mut ModelCatalog, sets: &Memberships, model: &str) {
    // Explicit prefixes resolve before bare names, including the Mistral entries Azure checks.
    if model
        .split_once('/')
        .is_some_and(|(prefix, _)| prefix.parse::<ProviderId>().is_ok())
    {
        return;
    }
    let current = catalog
        .entries
        .get(model)
        .map(|row| row.fields.metadata.litellm_provider.as_str());
    for &(set, provider) in INFERENCE {
        if current == Some(provider) {
            break;
        }
        if sets.get(&set).is_some_and(|names| names.contains(model)) {
            hint(catalog, model, provider);
            break;
        }
    }
}

fn hint<'view>(
    catalog: &'view mut ModelCatalog,
    name: &str,
    provider: &str,
) -> &'view mut CatalogEntry {
    let entry = catalog
        .entries
        .entry(name.to_owned())
        .or_insert_with(|| CatalogEntry {
            name: name.to_owned(),
            fields: ModelFields::default(),
            prices: PriceFields::default(),
        });
    provider.clone_into(&mut entry.fields.metadata.litellm_provider);
    entry
}

fn private_key(catalog: &ModelCatalog, index: &mut usize) -> String {
    // An explicit provider prefix never participates in bare-name inference.
    loop {
        let candidate = format!("cohere_chat/{index}");
        *index = index.saturating_add(1);
        if catalog.entries.contains_key(&candidate) {
            continue;
        }
        return candidate;
    }
}

// Prefix checks use metadata aliases. Keep their targets separate from mutable bare-name inference.
fn prefix_members(catalog: &mut ModelCatalog, source: &ModelCatalog, history: &Memberships) {
    let chat = history.get(&Set::CohereChat);
    catalog.lookup.clone_from(&source.lookup);
    let mut targets = BTreeMap::new();
    let mut index = 0_usize;
    for name in source.lookup.keys().chain(chat.into_iter().flatten()) {
        let row = source.metadata(name);
        let canonical = row.map_or(name.as_str(), |model| model.model);
        let provider = if chat.is_some_and(|names| names.contains(name)) {
            "cohere_chat"
        } else if let Some(model) = row {
            model.provider
        } else {
            continue;
        };
        // A later registration can outrank Cohere chat even if the two views agree now.
        if provider != "cohere_chat"
            && catalog
                .metadata(name)
                .is_some_and(|current| current.provider == provider)
        {
            continue;
        }
        let target = targets.entry((canonical, provider)).or_insert_with(|| {
            let key = private_key(catalog, &mut index);
            let entry = hint(catalog, &key, provider);
            canonical.clone_into(&mut entry.name);
            entry.fields.metadata.mode = row.and_then(|model| model.mode);
            Arc::<str>::from(key)
        });
        catalog.lookup.insert(name.clone(), Arc::clone(target));
    }
}

pub(super) fn expanded(source: &ModelCatalog) -> ModelCatalog {
    let mut catalog = ModelCatalog::default();
    for name in source.lookup.keys() {
        if let Some(row) = source.metadata(name) {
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
    for key in history.get(&Set::MistralChat).into_iter().flatten() {
        if key.starts_with("mistral/") {
            hint(&mut catalog, key, "mistral");
        }
    }
    prefix_members(&mut catalog, source, history);
    catalog
}
