use super::args::JsonObject;
use super::call::PreparedTimeout;
use super::error::{CompletionRequestError, PricingFailure};
use async_trait::async_trait;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::responses_bridge::ResponsesBridgeCapabilities;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::merge::update_dictionary;
use betterlite_models::params::{
    ChatParameters, ParameterError, ParameterMapping, ParameterPolicy,
};
use betterlite_models::request_pricing::entry::{build_custom_pricing_entry, router_deployment_id};
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_prompts::message_content::Message;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use thiserror::Error;
pub struct ProviderLookup<'request> {
    pub model: &'request str,
    pub custom_llm_provider: Option<&'request str>,
    pub api_base: Option<&'request str>,
    pub api_key: Option<&'request SecretString>,
}
pub struct ChatPolicy<'config> {
    pub translates_developer_role: bool,
    pub mapper: Option<&'config dyn OptionalParamsMapper>,
}
pub struct ParameterMappingRequest<'request> {
    pub model: &'request str,
    pub custom_llm_provider: &'request str,
    pub base_model: Option<&'request str>,
    pub parameters: &'request ChatParameters,
    pub policy: &'request ParameterPolicy,
}
pub struct CacheSeedRequest<'request> {
    pub messages: &'request [Message],
    pub model: &'request str,
    pub custom_llm_provider: Option<&'request str>,
    pub tools: Option<&'request [Json]>,
    pub enable_prompt_caching: Option<bool>,
    pub api_base: Option<&'request str>,
}
pub struct PromptRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub non_default_params: JsonObject,
    pub prompt_id: Option<String>,
    pub prompt_variables: Option<JsonObject>,
    pub prompt_label: Option<String>,
    pub prompt_version: Option<i64>,
}
#[derive(Clone, Debug)]
pub struct PromptOutcome {
    pub model: String,
    pub messages: Vec<Message>,
    pub non_default_params: JsonObject,
}
#[derive(Debug, Error)]
#[error("{message}")]
pub struct PromptManagementError {
    pub status_code: u16,
    pub message: String,
}
pub struct EnvironmentUpdate<'update> {
    pub model: &'update str,
    pub user: Option<&'update str>,
    pub optional_params: &'update JsonObject,
    pub litellm_params: &'update CallParams,
    pub custom_llm_provider: Option<&'update str>,
}
pub struct TimeoutRequest<'request> {
    pub model_timeout: Option<&'request Json>,
    pub timeout: Option<&'request Json>,
    pub request_timeout: Option<&'request Json>,
    pub configured_request_timeout: Option<f64>,
    pub custom_llm_provider: &'request str,
}
pub trait CompletionTimeout: Sync {
    fn resolve(
        &self,
        request: &TimeoutRequest<'_>,
    ) -> Result<PreparedTimeout, CompletionRequestError>;
}
pub trait ModelMetadata: Sync {
    fn resolve_provider(
        &self,
        request: &ProviderLookup<'_>,
    ) -> Result<ResolvedModel, ResolutionError>;
    fn chat_policy<'config>(
        &'config self,
        model: &str,
        provider: &str,
        base_model: Option<&str>,
    ) -> ChatPolicy<'config>;
    fn parameter_mapping(
        &self,
        request: &ParameterMappingRequest<'_>,
    ) -> Result<ParameterMapping, ParameterError>;
}
#[async_trait]
pub trait PromptManagement: Sync {
    fn seed_cache_control(
        &self,
        request: &CacheSeedRequest<'_>,
        non_default_params: &mut JsonObject,
    );
    fn should_run(
        &self,
        prompt_id: Option<&str>,
        non_default_params: &JsonObject,
        tools: Option<&[Json]>,
    ) -> bool;
    async fn get_chat_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError>;
    async fn async_completion_prompt(
        &self,
        request: PromptRequest,
    ) -> Result<PromptOutcome, PromptManagementError>;
}
#[async_trait]
pub trait PricingRegistration: Sync {
    async fn register_custom_pricing(
        &self,
        request: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure>;
    fn deployment_pricing(&self, id: &str) -> JsonObject {
        self.registered_pricing(id)
    }
    // the entry earlier registrations left under a cost map key, which a mock stream bills with
    #[cfg_attr(test, mutants::skip)]
    fn registered_pricing(&self, _key: &str) -> JsonObject {
        JsonObject::new()
    }
}
// LiteLLM's model_cost grows without bound, so the retained table refuses a new key past this many
pub const MAX_REGISTERED_PRICES: usize = 4096;
// merged nested tables can grow one key at a time, so the compact JSON of every entry together is bounded too
pub const MAX_REGISTERED_BYTES: usize = 16 * 1024 * 1024;
// LiteLLM's model_cost outlives a call: a Router call registers under its deployment id, a direct one under provider/model
#[derive(Debug, Default)]
pub struct RetainedPricing {
    pub entries: Mutex<BTreeMap<String, JsonObject>>,
    pub bytes: AtomicUsize,
}
#[async_trait]
impl PricingRegistration for RetainedPricing {
    async fn register_custom_pricing(
        &self,
        request: &CustomPricingRequest<'_>,
    ) -> Result<(), PricingFailure> {
        let provider = request.custom_llm_provider;
        let entry = build_custom_pricing_entry(provider, request.kwargs, request.model_info);
        let shared = || format!("{provider}/{}", request.model);
        let key = router_deployment_id(request.kwargs)?.unwrap_or_else(shared);
        let size =
            |value: &JsonObject| serde_json::to_vec(value).map_or(usize::MAX, |text| text.len());
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_REGISTERED_PRICES && !entries.contains_key(&key) {
            let limit = MAX_REGISTERED_PRICES;
            return Err(PricingFailure::Full { limit });
        }
        let limit = MAX_REGISTERED_BYTES;
        let previous = entries.get(&key);
        let before = previous.map_or(0, size);
        let mut merged = previous.cloned().unwrap_or_default();
        update_dictionary(&mut merged, &entry);
        let retained = self.bytes.load(Ordering::Relaxed).saturating_sub(before);
        let total = retained.saturating_add(size(&merged));
        if total > limit {
            return Err(PricingFailure::TooLarge { limit });
        }
        self.bytes.store(total, Ordering::Relaxed);
        entries.insert(key, merged);
        Ok(())
    }
    fn registered_pricing(&self, key: &str) -> JsonObject {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.get(key).cloned().unwrap_or_default()
    }
}
pub trait CompletionLogging: Sync {
    fn update_environment(&self, update: &EnvironmentUpdate<'_>);
}
pub struct CompletionPorts<'ports> {
    pub model_metadata: &'ports dyn ModelMetadata,
    pub prompt: &'ports dyn PromptManagement,
    pub bridge: &'ports (dyn ResponsesBridgeCapabilities + Sync),
    pub pricing: &'ports dyn PricingRegistration,
    pub logging: &'ports dyn CompletionLogging,
    pub timeout: &'ports dyn CompletionTimeout,
}
