use super::args::JsonObject;
use super::call::PreparedTimeout;
use super::error::{CompletionRequestError, PricingFailure};
use async_trait::async_trait;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper;
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;
use betterlite_core::responses_bridge::ResponsesBridgeCapabilities;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::merge;
use betterlite_models::params::{
    ChatParameters, ParameterError, ParameterMapping, ParameterPolicy,
};
use betterlite_models::request_pricing::custom_fields::CUSTOM_PRICING_FIELDS as FIELDS;
use betterlite_models::request_pricing::entry::build_custom_pricing_entry;
use betterlite_models::request_pricing::error::DeploymentIdError::NotScalar;
use betterlite_models::request_pricing::register::CustomPricingRequest;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_prompts::message_content::Message;
use secrecy::SecretString;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::iter::once;
use std::sync::{Arc, Mutex, PoisonError};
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
    #[source]
    pub source: Option<Box<PromptRuntimeError>>,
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
    fn retained(&self) -> RetainedPricing {
        RetainedPricing::default()
    }
}
pub const MAX_REGISTERED_PRICES: usize = 4096;
// Cap aggregate UTF-8 keys and compact JSON entries, including nested tables that grow one update at a time.
pub const MAX_REGISTERED_BYTES: usize = 0x0100_0000;
type Entries = BTreeMap<String, (JsonObject, usize)>;
#[derive(Clone, Debug, Default)]
pub struct RetainedPricing {
    pub(crate) state: Arc<Mutex<(Entries, usize)>>,
}
const TOO_LARGE: PricingFailure = PricingFailure::TooLarge {
    limit: MAX_REGISTERED_BYTES,
};
type Checked<T = ()> = Result<T, PricingFailure>;
struct Bytes(usize);
impl Write for Bytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.0.checked_sub(buf.len());
        self.0 = left.ok_or_else(|| io::Error::other(TOO_LARGE))?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Bytes {
    fn charge<T>(&mut self, value: &T, separators: usize) -> Checked
    where
        T: Serialize,
    {
        self.0 = self.0.checked_sub(separators).ok_or(TOO_LARGE)?;
        serde_json::to_writer(self, value).map_err(|_encoding| TOO_LARGE)
    }
    fn preflight(&mut self, fields: &JsonObject, info: Option<&JsonObject>) -> Checked {
        let defaults = ["mode", "supports_prompt_caching", "max_tokens"];
        let metadata = defaults.map(|name| (name, info.and_then(|data| data.get(name))));
        let prices = FIELDS.iter().map(|&name| (name, fields.get(name)));
        for (field, item) in prices.chain(metadata) {
            if let Some(value) = item.filter(|value| !matches!(value, Json::Null)) {
                self.charge(&field, 2)?;
                self.charge(value, 0)?;
            }
        }
        Ok(())
    }

    // update_dictionary merges the outer object and just one level of nested objects.
    fn charge_retained(&mut self, old: &JsonObject, new: &JsonObject) -> Checked {
        let nested = new.iter().filter_map(|(name, value)| {
            let previous = old.get(name).and_then(object);
            previous.zip(object(value))
        });
        for (base, update) in once((old, new)).chain(nested) {
            let retained = base.iter().filter(|(name, _)| !update.contains_key(*name));
            // The first field of an empty object needs a colon but no leading comma.
            let mut separators = if update.is_empty() { 1 } else { 2 };
            for (key, value) in retained {
                self.charge(key, separators)?;
                self.charge(value, 0)?;
                separators = 2;
            }
        }
        Ok(())
    }
}

impl RetainedPricing {
    #[must_use]
    pub fn registered_pricing(&self, key: &str) -> JsonObject {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = state.0.get(key);
        entry.map_or_else(JsonObject::new, |(row, _)| row.clone())
    }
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
                *value = merge::convert_stringified_numbers(text);
            }
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (entries, bytes) = &mut *state;
        if entries.len() >= MAX_REGISTERED_PRICES && !entries.contains_key(key) {
            let limit = MAX_REGISTERED_PRICES;
            return Err(PricingFailure::Full { limit });
        }
        let previous = entries.get(key);
        let total = bytes.saturating_sub(previous.map_or(0, |(_, size)| *size));
        let mut budget = Bytes(MAX_REGISTERED_BYTES.saturating_sub(total));
        budget.charge(&update, key.len())?;
        if let Some((old, _)) = previous {
            budget.charge_retained(old, &update)?;
        }
        let after = MAX_REGISTERED_BYTES.saturating_sub(budget.0);
        let (rates, stored) = entries.entry(key.to_owned()).or_default();
        merge::update_dictionary(rates, &update);
        *stored = after.saturating_sub(total);
        *bytes = after;
        Ok(())
    }
}
// Keep even arbitrary-precision numeric ids borrowed until retain has checked the key.
pub(crate) fn deployment_id(kwargs: &JsonObject) -> Checked<Option<&str>> {
    for bucket in ["litellm_metadata", "metadata"] {
        let data = kwargs.get(bucket).and_then(object);
        let info = data.and_then(|row| object(row.get("model_info")?));
        match info.and_then(|row| row.get("id")) {
            None | Some(Json::Null) => {}
            Some(Json::Text(id)) => return Ok(Some(id)),
            Some(Json::Number(id)) => return Ok(Some(id.as_str())),
            Some(Json::Bool(_) | Json::Object(_) | Json::List(_)) => {
                return Err(PricingFailure::from(NotScalar { bucket }));
            }
        }
    }
    Ok(None)
}
#[async_trait]
impl PricingRegistration for RetainedPricing {
    async fn register_custom_pricing(&self, request: &CustomPricingRequest<'_>) -> Checked {
        let provider = request.custom_llm_provider;
        if let Some(id) = deployment_id(request.kwargs)? {
            return self.retain(id, provider, request.kwargs, request.model_info);
        }
        let length = provider.len().saturating_add(request.model.len());
        MAX_REGISTERED_BYTES.checked_sub(length).ok_or(TOO_LARGE)?;
        let key = format!("{provider}/{}", request.model);
        self.retain(&key, provider, request.kwargs, request.model_info)
    }
    fn retained(&self) -> RetainedPricing {
        self.clone()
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
