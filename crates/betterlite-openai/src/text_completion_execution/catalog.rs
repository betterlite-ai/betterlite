use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_model_sets::{ProviderModelSet, ProviderModelSets};
use betterlite_models::source::CatalogSnapshot;

use crate::chat::deployment::{ChatDeployment, Provider};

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
    // B203 bridges chat models and hosted providers without a separate text endpoint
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

// An explicit provider wins even if a custom cost map lists the same name as an OpenAI text model.
fn prefixed_route(model: &str) -> Option<CompletionRoute> {
    let (slug, bare) = model.split_once('/')?;
    let provider = match slug {
        "text-completion-openai" => ProviderId::TextCompletionOpenai,
        "text-completion-inception" => ProviderId::TextCompletionInception,
        "together_ai" => ProviderId::TogetherAi,
        "fireworks_ai" => ProviderId::FireworksAi,
        "groq" | "perplexity" | "nvidia_nim" | "cloudflare" => {
            return Some(CompletionRoute::Chat {
                model: bare.to_owned(),
            });
        }
        _ => return None,
    };
    Some(CompletionRoute::Text {
        model: bare.to_owned(),
        provider,
    })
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
        Provider::Unsupported { model } => match prefixed_route(model) {
            Some(route) => route,
            None if catalog.text_models.contains(model) => CompletionRoute::Text {
                model: model.clone(),
                provider: ProviderId::TextCompletionOpenai,
            },
            None => CompletionRoute::Unsupported {
                provider: deployment.litellm_model.clone(),
            },
        },
    }
}
