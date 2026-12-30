use super::args::JsonObject;
use super::call::PreparedTimeout;
use super::error::{CompletionRequestError, PricingFailure};
use async_trait::async_trait;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_core::responses_bridge::ResponsesBridgeCapabilities;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::merge::{
    convert_stringified_numbers, update_dictionary,
};
use betterlite_models::params::{
    ChatParameters, ParameterError, ParameterMapping, ParameterPolicy,
};
use betterlite_models::request_pricing::custom_fields::CUSTOM_PRICING_FIELDS;
use betterlite_models::request_pricing::entry::{build_custom_pricing_entry, router_deployment_id};
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_prompts::message_content::Message;
use secrecy::SecretString;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{self, Write};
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
    #[cfg_attr(test, mutants::skip)]
    fn registered_pricing(&self, _key: &str) -> JsonObject {
        JsonObject::new()
    }
}
pub const MAX_REGISTERED_PRICES: usize = 4096;
// Cap aggregate UTF-8 keys and compact JSON entries, including nested tables that grow one update at a time.
pub const MAX_REGISTERED_BYTES: usize = 0x0100_0000;
// LiteLLM's model_cost outlives a call: a Router call registers under its deployment id, a direct one under provider/model
#[derive(Debug, Default)]
pub struct RetainedPricing {
    entries: Mutex<BTreeMap<String, (JsonObject, usize)>>,
    pub(crate) bytes: AtomicUsize,
}
const TOO_LARGE: PricingFailure = PricingFailure::TooLarge {
    limit: MAX_REGISTERED_BYTES,
};
type Checked<T = ()> = Result<T, PricingFailure>;
struct Bytes(usize);
impl Write for Bytes {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let left = self.0.checked_sub(data.len());
        self.0 = left.ok_or_else(|| io::Error::other(TOO_LARGE))?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Bytes {
    fn charge<T: Serialize>(&mut self, value: &T, separators: usize) -> Checked {
        self.0 = self.0.checked_sub(separators).ok_or(TOO_LARGE)?;
        serde_json::to_writer(self, value).map_err(|_encoding| TOO_LARGE)
    }
    fn preflight(&mut self, fields: &JsonObject, info: Option<&JsonObject>) -> Checked {
        let defaults = ["mode", "supports_prompt_caching", "max_tokens"];
        let prices = CUSTOM_PRICING_FIELDS
            .iter()
            .map(|name| (*name, fields.get(*name)));
        let metadata = defaults.map(|name| (name, info.and_then(|data| data.get(name))));
        for (field, item) in prices.chain(metadata) {
            if let Some(value) = item.filter(|value| !matches!(value, Json::Null)) {
                self.charge(&field, 2)?;
                self.charge(value, 0)?;
            }
        }
        Ok(())
    }
    // update_dictionary keeps absent keys. Count their separators only where the merged map needs them.
    fn keep(&mut self, old: &JsonObject, new: &JsonObject) -> Checked {
        let mut comma = !new.is_empty();
        for (key, value) in old {
            if !new.contains_key(key) {
                self.charge(key, if comma { 2 } else { 1 })?;
                self.charge(value, 0)?;
                comma = true;
            }
        }
        Ok(())
    }
}
impl RetainedPricing {
    pub fn retain(
        &self,
        key: &str,
        provider: &str,
        fields: &JsonObject,
        info: Option<&JsonObject>,
    ) -> Checked {
        let mut room = Bytes(MAX_REGISTERED_BYTES);
        room.charge(&("litellm_provider", provider), key.len())?;
        room.preflight(fields, info)?;
        let mut update = build_custom_pricing_entry(provider, fields, info);
        if update.len() == 1 {
            return Ok(());
        }
        for value in update.values_mut() {
            if let Json::Text(text) = value {
                *value = convert_stringified_numbers(text);
            }
        }
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_REGISTERED_PRICES && !entries.contains_key(key) {
            let limit = MAX_REGISTERED_PRICES;
            return Err(PricingFailure::Full { limit });
        }
        let previous = entries.get(key);
        let before = previous.map_or(0, |(_, size)| *size);
        let total = self.bytes.load(Ordering::Relaxed).saturating_sub(before);
        let size = merged_size(key, previous.map(|(old, _)| old), &update)?;
        let after = total.saturating_add(size);
        if after > MAX_REGISTERED_BYTES {
            return Err(TOO_LARGE);
        }
        let (rates, stored) = entries.entry(key.to_owned()).or_default();
        update_dictionary(rates, &update);
        *stored = size;
        self.bytes.store(after, Ordering::Relaxed);
        Ok(())
    }
}
// Count the prospective one-level merge before copying any part of the retained entry.
fn merged_size(key: &str, previous: Option<&JsonObject>, update: &JsonObject) -> Checked<usize> {
    let mut budget = Bytes(MAX_REGISTERED_BYTES);
    budget.charge(update, key.len())?;
    if let Some(old) = previous {
        budget.keep(old, update)?;
        for (name, value) in update {
            if let (Some(Json::Object(base)), Json::Object(new)) = (old.get(name), value) {
                budget.keep(base, new)?;
            }
        }
    }
    Ok(MAX_REGISTERED_BYTES.saturating_sub(budget.0))
}
#[async_trait]
impl PricingRegistration for RetainedPricing {
    async fn register_custom_pricing(&self, request: &CustomPricingRequest<'_>) -> Checked {
        let provider = request.custom_llm_provider;
        // A text ID is already the complete key. Borrow it until the registration fits.
        for bucket in ["litellm_metadata", "metadata"] {
            if let Some(data) = request.kwargs.get(bucket).and_then(object)
                && let Some(info) = data.get("model_info").and_then(object)
            {
                match info.get("id") {
                    None | Some(Json::Null) => {}
                    Some(Json::Text(id)) => {
                        return self.retain(id, provider, request.kwargs, request.model_info);
                    }
                    Some(Json::Number(_) | Json::Bool(_) | Json::Object(_) | Json::List(_)) => {
                        break;
                    }
                }
            }
        }
        let key = if let Some(id) = router_deployment_id(request.kwargs)? {
            id
        } else {
            let length = provider.len().saturating_add(request.model.len());
            MAX_REGISTERED_BYTES.checked_sub(length).ok_or(TOO_LARGE)?;
            format!("{provider}/{}", request.model)
        };
        self.retain(&key, provider, request.kwargs, request.model_info)
    }
    fn registered_pricing(&self, key: &str) -> JsonObject {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(key)
            .map_or_else(JsonObject::new, |(row, _)| row.clone())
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
