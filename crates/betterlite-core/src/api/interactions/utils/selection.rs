use std::sync::Arc;

use betterlite_context::call_context::CallState;
use betterlite_http::interactions::create::CreateInteractionConfig;
use betterlite_interactions::types::response::InteractionsApiResponse;

use crate::api::interactions::create::request::InteractionConfigLookup;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractionsProvider {
    GoogleAiStudio,
    VertexAi,
}

pub struct InteractionConfigs<Config> {
    pub studio: Arc<Config>,
    pub vertex: Arc<Config>,
}

impl<Config> InteractionConfigs<Config> {
    #[must_use]
    pub const fn for_provider(&self, provider: InteractionsProvider) -> &Arc<Config> {
        match provider {
            InteractionsProvider::GoogleAiStudio => &self.studio,
            InteractionsProvider::VertexAi => &self.vertex,
        }
    }
}

impl<Config> InteractionConfigLookup for InteractionConfigs<Config>
where
    Config: CreateInteractionConfig<Output = InteractionsApiResponse> + Send + Sync,
{
    type Config = Config;

    fn config_for_call(
        &self,
        provider: InteractionsProvider,
        _model: Option<&str>,
        _call_state: Option<CallState>,
    ) -> Option<Arc<Self::Config>> {
        Some(Arc::clone(self.for_provider(provider)))
    }
}

// LiteLLM compares against LlmProviders' values, so the match is case-sensitive and exact
#[must_use]
pub fn select_interactions_provider(provider: Option<&str>) -> Option<InteractionsProvider> {
    match provider? {
        "gemini" => Some(InteractionsProvider::GoogleAiStudio),
        "vertex_ai" | "vertex_ai_beta" => Some(InteractionsProvider::VertexAi),
        _ => None,
    }
}
