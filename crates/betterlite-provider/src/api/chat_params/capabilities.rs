use std::convert::Infallible;
use std::future::Future;

use betterlite_models::model_capability_predicates::{
    CapabilityPredicates as _, CapabilityRequest, NamedCapability,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_openai::edenai_chat::ReasoningLookup as OpenAiReasoning;
use betterlite_openai::reasoning_models::{ReasoningCapabilities, catalogue_declares_default};
use betterlite_vertex::gemini_options::params::ReasoningSupport;
use futures_util::FutureExt as _;

use super::sources::Sources;
use crate::bedrock_dispatch::transform::Environment;

// The Azure o-series and gpt-5 configs read the cost map through B2221's predicates.
pub(super) struct Reasoning<'call, 'environment> {
    pub(super) environment: &'call mut Environment<'environment>,
    pub(super) cost_map: &'call ModelCostMap,
}

impl ReasoningCapabilities for Reasoning<'_, '_> {
    fn supports_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        self.environment.supports_factory(request, key)
    }

    fn declared_value_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        self.environment.declared_value_factory(request, key)
    }

    fn is_explicitly_disabled_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> + Send {
        self.environment
            .is_explicitly_disabled_factory(request, key)
    }

    fn supports_response_schema(
        &mut self,
        request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> + Send {
        self.environment.supports_response_schema(request)
    }

    fn catalogue_declares_default(&mut self) -> bool {
        catalogue_declares_default(self.cost_map.entries.values().map(|raw| raw.get()))
    }
}

// supports_reasoning as each config asks it: Vertex Gemini with no provider, AI Studio as gemini, Vertex Mistral as vertex_ai.
pub(super) struct ReasoningLookup<'call, 'sources> {
    pub(super) sources: &'call Sources<'sources>,
    pub(super) provider: Option<&'static str>,
}

impl ReasoningSupport for ReasoningLookup<'_, '_> {
    fn supports_reasoning(&self, model: &str) -> bool {
        let mut keys = ModelCostKeys::default();
        let mut environment = self.sources.environment(&mut keys);
        let request = CapabilityRequest {
            model,
            custom_llm_provider: self.provider,
        };
        // Without live metadata or HF reads the lookup finishes on its first poll.
        environment
            .supports_factory(&request, NamedCapability::Reasoning.key())
            .now_or_never()
            .unwrap_or(false)
    }
}

// The OpenAI-compatible host configs ask the same supports_reasoning through their own lookup trait.
impl OpenAiReasoning for ReasoningLookup<'_, '_> {
    type Error = Infallible;

    fn supports_reasoning(&self, model: &str) -> Result<bool, Infallible> {
        Ok(ReasoningSupport::supports_reasoning(self, model))
    }
}
