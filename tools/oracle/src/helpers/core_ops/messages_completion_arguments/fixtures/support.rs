use std::convert::Infallible;
use std::future::{Future, ready};

use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest, ModelMetadata, ProviderLookup, ProviderResolution,
    ResolvedTarget,
};
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;

use betterlite_oracle_helper_api::error::HelperError;

// the adapter's declared parameters are unknown to a case, and the scripted translation reads none of them
pub(super) struct Declared;

impl SupportedParameterSource for Declared {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(None)
    }
}

// the scripted translation never reads a capability, so every predicate reads absent
pub(super) struct Unsupported;

impl CapabilityPredicates for Unsupported {
    fn supports_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn declared_value_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn is_explicitly_disabled_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn supports_native_streaming(
        &mut self,
        _request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = Json> + Send {
        ready(Json::Null)
    }

    fn supports_response_schema(
        &mut self,
        _request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }
}

// the cases keep the reasoning policy quiet, so the model map answers only what a quiet policy asks
pub(super) struct Metadata {
    pub cost: ModelCostMap,
}

impl ModelMetadata for Metadata {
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

pub(super) struct NoProvider;

impl ProviderResolution for NoProvider {
    fn resolve(&self, _lookup: &ProviderLookup<'_>) -> Option<ResolvedTarget> {
        None
    }
}

pub(super) struct NoBridge;

impl BridgePolicy for NoBridge {
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Err(ModelInfoError::Unknown {
            model: request.model.to_owned(),
        })
    }
}

pub(super) fn empty_cost() -> Result<ModelCostMap, Box<HelperError>> {
    ModelCostMap::parse(b"{}").map_err(|source| {
        Box::new(HelperError {
            class: "InvalidInput".to_owned(),
            status: None,
            error_type: None,
            param: None,
            code: None,
            message: source.to_string(),
        })
    })
}
