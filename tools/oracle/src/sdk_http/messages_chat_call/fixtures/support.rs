use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ModelMetadata, ProviderLookup, ProviderResolution,
    ResolvedTarget,
};
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;

// litellm.completion reads these itself, so none of them may reach the provider body
pub(super) const LITELLM_REQUEST_KEYS: [&str; 13] = [
    "api_base",
    "api_key",
    "api_version",
    "base_url",
    "caching",
    "context_window_fallback_dict",
    "extra_headers",
    "max_retries",
    "mock_delay",
    "mock_timeout",
    "num_retries",
    "stream_timeout",
    "timeout",
];

// The reasoning policy reads a model's metadata, its provider and the responses bridge; the cases keep it quiet.
pub(super) struct Quiet {
    pub(super) cost: ModelCostMap,
}

impl ModelMetadata for Quiet {
    fn model_info(
        &self,
        _model: Option<&str>,
        _custom_llm_provider: Option<&str>,
    ) -> Option<ModelInfo> {
        None
    }

    fn model_cost(&self) -> &ModelCostMap {
        &self.cost
    }
}

impl ProviderResolution for Quiet {
    fn resolve(&self, _lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        None
    }
}

impl BridgePolicy for Quiet {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Err(ModelInfoError::Unknown {
            model: request.model.to_owned(),
        })
    }
}
