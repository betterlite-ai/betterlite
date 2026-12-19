use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_redact::error::RedactionError;

use crate::api::responses_chat_options::capabilities::CompletionBridgeProbe;
use crate::responses_bridge::{BridgeRequest, ModelInfoError};

// The shadow call names no provider, so LiteLLM's adapter resolves no declared params for it
pub struct NoParameters;

impl SupportedParameterSource for NoParameters {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        Ok(None)
    }
}

// LiteLLM reads capabilities from its bundled model map; the shadow call carries no model metadata, so none are known
pub struct NoCapabilities;

impl CapabilityPredicates for NoCapabilities {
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

// an unmapped model never routes back through the Responses API, so a summary only drops from the chat request
pub struct NoBridge;

impl CompletionBridgeProbe for NoBridge {
    fn bridges_back(&self, _request: &BridgeRequest<'_>) -> Result<bool, ModelInfoError> {
        Ok(false)
    }
}

// B908's message conversion reads and writes a cache; the shadow call never asks it to store anything
pub fn empty_cache() -> Result<DualLocalCache, RedactionError> {
    DualLocalCache::with_clock(Arc::new(|| {
        // A zero clock means any entry stored here never ages out; shadow calls never store tool calls.
        0.0_f64
    }))
}
