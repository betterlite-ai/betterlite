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

pub(super) fn plain_cohere(model: &str, history: &Memberships) -> bool {
    model.strip_prefix("cohere/").is_some_and(|name| {
        history
            .get(&Set::CohereChat)
            .is_none_or(|chat| !chat.contains(name))
    })
}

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
    let Some(names) = history.get(&set) else {
        return;
    };
    let mut key = format!("{provider}/");
    while catalog.entries.contains_key(&key) {
        key.push('/');
    }
    hint(catalog, &key, provider);
    let canonical = Arc::<str>::from(key);
    for name in names {
        if catalog
            .metadata(name)
            .is_none_or(|row| row.provider != provider)
        {
            catalog.lookup.insert(name.clone(), Arc::clone(&canonical));
        }
    }
}

pub(super) fn provider_catalog(source: &ModelCatalog, history: &Memberships) -> ModelCatalog {
    let mut catalog = ModelCatalog {
        entries: source.entries.clone(),
        lookup: source.lookup.clone(),
        generalizations: CatalogGeneralizations::install(source.generalizations.rules.clone()).0,
        warnings: Vec::new(),
        revision: source.revision.clone(),
        adopted_size: source.adopted_size,
    };
    for &(set, provider) in INFERENCE.iter().rev() {
        if let Some(names) = history.get(&set) {
            for name in names {
                hint(&mut catalog, name, provider);
            }
        }
    }
    prefix_members(&mut catalog, history, Set::MistralChat, "mistral");
    prefix_members(&mut catalog, history, Set::CohereChat, "cohere_chat");
    if let (Some(chat), Some(mistral)) = (
        history.get(&Set::CohereChat),
        history.get(&Set::MistralChat),
    ) {
        // The resolver has one prefix slot per key. Azure also tests the suffix for chat membership.
        for key in chat.intersection(mistral) {
            if let Some(suffix) = key.strip_prefix("mistral/")
                && let Some(alias) = catalog.lookup.get(key).map(Arc::clone)
            {
                catalog.lookup.insert(suffix.to_owned(), alias);
            }
        }
    }
    catalog
}
