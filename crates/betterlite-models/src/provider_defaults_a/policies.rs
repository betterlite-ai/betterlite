use std::collections::BTreeSet;
use std::sync::Arc;

use secrecy::SecretString;

use crate::catalog::ModelCatalog;
use crate::provider_model_sets::{ProviderModelSet, ProviderModelSets};

#[derive(Debug, Clone, Default)]
pub struct ModelSets {
    pub openai_chat: BTreeSet<String>,
    pub openai_text_completion: BTreeSet<String>,
    pub ai21_chat: BTreeSet<String>,
}

impl ModelSets {
    // add_known_models folds a map into the sets it already holds, so a reload never drops a model
    pub fn add_known_models(&mut self, catalog: &ModelCatalog) {
        let mut known = ProviderModelSets::default();
        known.add_known_models(catalog);
        let mut take = |set: ProviderModelSet| known.sets.remove(&set).unwrap_or_default();
        self.openai_chat
            .extend(take(ProviderModelSet::OpenAiChatCompletion));
        self.openai_text_completion
            .extend(take(ProviderModelSet::OpenAiTextCompletion));
        self.ai21_chat.extend(take(ProviderModelSet::Ai21Chat));
    }
}

// B2207 resolves these through its Mantle input policy; the defaults table only substitutes them.
#[derive(Debug, Clone)]
pub struct MantleEndpoint {
    pub api_base: String,
    pub api_key: Option<SecretString>,
    pub base_model: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderPolicies {
    pub models: ModelSets,
    pub mantle: Option<MantleEndpoint>,
}

// the oracle's provider_defaults_a helper writes ModelSets in place, so the context takes its own copy of the store's sets
impl From<Arc<ModelSets>> for ProviderPolicies {
    fn from(models: Arc<ModelSets>) -> Self {
        Self {
            models: Arc::unwrap_or_clone(models),
            mantle: None,
        }
    }
}
