use super::args::{CompletionArgs, JsonObject};
use betterlite_context::non_default_params::Params;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::fmt;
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
#[derive(Clone, Default)]
pub struct PreparedOptionalParams {
    pub params: Params,
    // JSON preserves the provider's value type until chat_body serializes the request.
    pub credentials: BTreeMap<String, SecretString>,
    pub dropped_fields: Vec<String>,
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
// Provider parameters and raw kwargs can both contain credentials at any depth.
impl fmt::Debug for PreparedOptionalParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedOptionalParams")
            .field("params", &self.params.keys().collect::<Vec<_>>())
            .field("credentials", &self.credentials.keys().collect::<Vec<_>>())
            .field("dropped_fields", &self.dropped_fields)
            .finish()
    }
}
impl fmt::Debug for PreparedCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedCall")
            .field("kwargs", &self.kwargs.keys().collect::<Vec<_>>())
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}
#[derive(Clone)]
pub struct FallbackCall {
    pub fallbacks: Vec<Json>,
    pub args: CompletionArgs,
}
#[derive(Clone)]
pub struct ModelListCall {
    pub deployments: Vec<JsonObject>,
    pub args: CompletionArgs,
}
// Fallback entries and deployments hold api keys, so only their count is shown.
impl fmt::Debug for FallbackCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FallbackCall")
            .field("fallbacks", &self.fallbacks.len())
            .field("args", &self.args)
            .finish()
    }
}
impl fmt::Debug for ModelListCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelListCall")
            .field("deployments", &self.deployments.len())
            .field("args", &self.args)
            .finish()
    }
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
