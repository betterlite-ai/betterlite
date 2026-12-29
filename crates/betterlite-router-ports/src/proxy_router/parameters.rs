use std::sync::Arc;

use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::entry::ModelFields;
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

fn hint(catalog: &mut ModelCatalog, name: &str, provider: &str) {
    let entry = catalog
        .entries
        .entry(name.to_owned())
        .or_insert_with(|| CatalogEntry {
            name: name.to_owned(),
            fields: ModelFields::default(),
            prices: PriceFields::default(),
        });
    provider.clone_into(&mut entry.fields.metadata.litellm_provider);
}

// Prefix classification uses metadata aliases, whereas bare-name inference reads entries directly.
fn prefix_members(catalog: &mut ModelCatalog, history: &Memberships, set: Set, provider: &str) {
    let mut key = format!("{provider}/");
    while catalog.entries.contains_key(&key) {
        key.push('/');
    }
    hint(catalog, &key, provider);
    let canonical = Arc::<str>::from(key);
    for name in history.get(&set).into_iter().flatten() {
        let existing = catalog.metadata(name);
        if existing.is_none_or(|row| row.provider != provider) {
            catalog.lookup.insert(name.clone(), Arc::clone(&canonical));
        }
    }
}

pub(super) fn provider_catalog(
    source: &ModelCatalog,
    history: &Memberships,
) -> (ModelCatalog, ModelCatalog) {
    let defaults = || CatalogGeneralizations::install(source.generalizations.rules.clone()).0;
    let mut catalog = ModelCatalog {
        entries: source.entries.clone(),
        lookup: source.lookup.clone(),
        generalizations: defaults(),
        warnings: Vec::new(),
        revision: source.revision.clone(),
        adopted_size: source.adopted_size,
    };
    for &(set, provider) in INFERENCE.iter().rev() {
        for name in history.get(&set).into_iter().flatten() {
            hint(&mut catalog, name, provider);
        }
    }
    prefix_members(&mut catalog, history, Set::MistralChat, "mistral");
    prefix_members(&mut catalog, history, Set::CohereChat, "cohere_chat");
    let mut overlap = ModelCatalog::default();
    if let (Some(chat), Some(mistral)) = (
        history.get(&Set::CohereChat),
        history.get(&Set::MistralChat),
    ) {
        // A shared key is a chat name for Cohere and a prefixed Mistral name only for Azure.
        for key in chat.intersection(mistral) {
            if let Some(name) = key.strip_prefix("mistral/") {
                let model = format!("azure/{name}");
                hint(&mut overlap, &model, "mistral");
                overlap.lookup.insert(key.clone(), Arc::from(model));
            }
        }
    }
    if !overlap.entries.is_empty() {
        overlap.generalizations = defaults();
    }
    (catalog, overlap)
}
