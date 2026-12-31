use super::args::{CompletionArgs, JsonObject};
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::names::DEFAULT_CHAT_COMPLETION_PARAMS;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_redact::structured::SensitiveDataMasker;
use secrecy::{ExposeSecret as _, SecretString};
use serde::ser::Error as _;
use std::fmt;
use std::mem::replace;
#[derive(Clone, Debug, PartialEq)]
pub enum PreparedTimeout {
    Seconds(f64),
    Phases(PreparedTimeoutPhases),
}
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedTimeoutPhases {
    pub connect: Option<f64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub pool: Option<f64>,
}
#[derive(Clone, Debug, Default)]
pub struct PreparedOptionalParams {
    pub params: Params,
    // the JSON text of each provider credential in credential_slots order, while params holds null in its place
    pub credentials: Vec<SecretString>,
    pub dropped_fields: Vec<String>,
}
impl PreparedOptionalParams {
    pub fn seal_credentials(&mut self) -> serde_json::Result<()> {
        for slot in credential_slots(&mut self.params) {
            let value = replace(slot, JsonValue::Null);
            self.credentials
                .push(SecretString::from(serde_json::to_string(&value)?));
        }
        Ok(())
    }
    pub fn body_params(&self) -> serde_json::Result<Params> {
        let mut params = self.params.clone();
        let slots = credential_slots(&mut params);
        if slots.len() != self.credentials.len() {
            return Err(serde_json::Error::custom(
                "a sealed credential lost its place",
            ));
        }
        for (slot, credential) in slots.into_iter().zip(&self.credentials) {
            *slot = serde_json::from_str(credential.expose_secret())?;
        }
        Ok(params)
    }
}
// the standard chat names carry schemas and messages, so only provider kwargs and extra_body are searched
fn credential_slots(params: &mut Params) -> Vec<&mut JsonValue> {
    let mut slots = Vec::new();
    let mut searched = params.iter_mut().filter(|(name, _)| {
        !DEFAULT_CHAT_COMPLETION_PARAMS
            .split_whitespace()
            .any(|known| known == name.as_str())
    });
    collect_slots(&SensitiveDataMasker::default(), &mut searched, &mut slots);
    slots
}
fn collect_slots<'a>(
    masker: &SensitiveDataMasker,
    fields: &mut dyn Iterator<Item = (&'a String, &'a mut JsonValue)>,
    slots: &mut Vec<&'a mut JsonValue>,
) {
    for (name, value) in fields {
        if masker.is_sensitive_key(name, &[]) {
            slots.push(value);
            continue;
        }
        match value {
            JsonValue::Object(inner) => collect_slots(masker, &mut inner.iter_mut(), slots),
            JsonValue::Array(items) => {
                collect_slots(
                    masker,
                    &mut items.iter_mut().map(|item| (name, item)),
                    slots,
                );
            }
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {}
        }
    }
}
#[derive(Clone, Default)]
pub struct PreparedCall {
    pub model: String,
    pub custom_llm_provider: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Option<Vec<Json>>,
    pub kwargs: JsonObject,
    pub options: PreparedOptionalParams,
    pub non_default_params: JsonObject,
    pub litellm_params: CallParams,
    pub headers: AdditionalHeaders,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub timeout: Option<PreparedTimeout>,
    pub max_retries: Option<i64>,
    pub stream: bool,
    pub choice_count: Option<u64>,
    pub model_info: JsonObject,
    pub hidden_params: JsonObject,
    pub custom_prompt_dict: JsonObject,
    pub base_model: Option<String>,
}
// kwargs holds the caller's raw keys and credentials, so Debug names them and leaves the values out
impl fmt::Debug for PreparedCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedCall")
            .field("model", &self.model)
            .field("custom_llm_provider", &self.custom_llm_provider)
            .field("kwargs", &self.kwargs.keys().collect::<Vec<_>>())
            .field("options", &self.options)
            .field("stream", &self.stream)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct FallbackCall {
    pub fallbacks: Vec<Json>,
    pub args: CompletionArgs,
}
#[derive(Clone, Debug)]
pub struct ModelListCall {
    pub deployments: Vec<JsonObject>,
    pub args: CompletionArgs,
}
#[derive(Clone, Debug)]
pub struct MockCall {
    pub call: PreparedCall,
    pub acompletion: bool,
    pub mock_delay: Option<Json>,
    pub prompt_tokens: Option<i64>,
}
#[derive(Clone, Debug)]
pub enum PreparedCompletion {
    Dispatch(PreparedCall),
    Fallbacks(FallbackCall),
    ModelList(ModelListCall),
    Mock(MockCall),
    ResponsesBridge(PreparedCall),
    McpLoop(PreparedCall),
}
