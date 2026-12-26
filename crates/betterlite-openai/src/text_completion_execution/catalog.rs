use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_model_sets::{ProviderModelSet, ProviderModelSets};
use betterlite_models::source::CatalogSnapshot;

use crate::chat::deployment::{ChatDeployment, Provider};

// text-completion-openai and text-completion-inception always take the text endpoint, and these openai_text_completion_compatible_providers do since the route sets text_completion
const TEXT_PROVIDERS: [(&str, ProviderId); 4] = [
    ("text-completion-openai", ProviderId::TextCompletionOpenai),
    (
        "text-completion-inception",
        ProviderId::TextCompletionInception,
    ),
    ("together_ai", ProviderId::TogetherAi),
    ("fireworks_ai", ProviderId::FireworksAi),
];

// The models LiteLLM's open_ai_chat_completion_models and open_ai_text_completion_models hold, as B193 builds them
#[derive(Debug, Clone, Default)]
pub struct CompletionCatalog {
    pub chat_models: BTreeSet<String>,
    pub text_models: BTreeSet<String>,
}

impl CompletionCatalog {
    #[must_use]
    pub fn new(catalog: &ModelCatalog) -> Self {
        let mut sets = ProviderModelSets::default();
        sets.add_known_models(catalog);
        Self {
            chat_models: sets
                .sets
                .remove(&ProviderModelSet::OpenAiChatCompletion)
                .unwrap_or_default(),
            text_models: sets
                .sets
                .remove(&ProviderModelSet::OpenAiTextCompletion)
                .unwrap_or_default(),
        }
    }

    // add_known_models only adds, so a reload keeps every model an earlier map listed routable
    #[must_use]
    pub fn grown(snapshot: &CatalogSnapshot, previous: Option<&Self>) -> Self {
        let mut grown = Self::new(&snapshot.catalog);
        if let Some(kept) = previous {
            grown.chat_models.extend(kept.chat_models.iter().cloned());
            grown.text_models.extend(kept.text_models.iter().cloned());
        }
        grown
    }
}

// Where main.py sends a completion request after its prompt dispatch and provider switch
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionRoute {
    // provider picks the text config slot the OpenAI text handler runs
    Text { model: String, provider: ProviderId },
    // a model in the chat catalog stays with the chat provider; B203 owns that bridge
    Chat { model: String },
    Unsupported { provider: String },
}

impl CompletionRoute {
    // the chat route's text bridge sends codestral models with main.py's OpenAI text config
    #[must_use]
    pub const fn text_provider(&self) -> ProviderId {
        match self {
            Self::Text { provider, .. } => *provider,
            Self::Chat { .. } | Self::Unsupported { .. } => ProviderId::TextCompletionOpenai,
        }
    }
}

#[must_use]
pub fn route_for(deployment: &ChatDeployment, catalog: &CompletionCatalog) -> CompletionRoute {
    match &deployment.provider {
        Provider::OpenAi { model: named } => {
            let model = named.clone();
            if catalog.chat_models.contains(&model) {
                CompletionRoute::Chat { model }
            } else {
                CompletionRoute::Text {
                    model,
                    provider: ProviderId::TextCompletionOpenai,
                }
            }
        }
        Provider::Unsupported { model } => {
            // main.py consults the chat catalog only for a bare openai model, so a text provider prefix always means the text endpoint
            let prefixed = model.split_once('/').and_then(|(slug, bare)| {
                TEXT_PROVIDERS
                    .iter()
                    .find_map(|(named, provider)| (*named == slug).then_some((bare, *provider)))
            });
            match prefixed {
                Some((bare, provider)) => CompletionRoute::Text {
                    model: bare.to_owned(),
                    provider,
                },
                None if catalog.text_models.contains(model) => CompletionRoute::Text {
                    model: model.clone(),
                    provider: ProviderId::TextCompletionOpenai,
                },
                None => CompletionRoute::Unsupported {
                    provider: deployment.litellm_model.clone(),
                },
            }
        }
    }
}
