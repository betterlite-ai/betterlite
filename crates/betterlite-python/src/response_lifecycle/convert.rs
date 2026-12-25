use std::collections::BTreeMap;

use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_core::api::responses_compact_call::call::CompactResponsesCall;
use betterlite_core::api::responses_lifecycle_call::input::{
    ResponsesInputItemsCall, ResponsesRetrieveCall,
};
use betterlite_core::api::responses_lifecycle_write::call::ResponsesLifecycleWriteCall;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_input::ResponsesInput;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

mod tests;

// The session settings text: the module-level values a call reads at call time, and an environment a test pins.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SessionWire {
    pub(crate) environment: Option<BTreeMap<String, String>>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) api_base: Option<String>,
    pub(crate) openai_key: Option<SecretString>,
    pub(crate) drop_params: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConvertError {
    #[error("the responses payload is not valid JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
}

// get_responses' payload: the response id, the headers and body it forwards and the litellm_params it reads
pub(crate) fn read_retrieve(text: &str) -> Result<ResponsesRetrieveCall, ConvertError> {
    let call = serde_json::from_str::<ResponsesRetrieveCall>(text)
        .map_err(|source| ConvertError::Json { source })?;
    Ok(call)
}

// list_input_items' payload: the same identity fields plus the five query arguments
pub(crate) fn read_input_items(text: &str) -> Result<ResponsesInputItemsCall, ConvertError> {
    let call = serde_json::from_str::<ResponsesInputItemsCall>(text)
        .map_err(|source| ConvertError::Json { source })?;
    Ok(call)
}

// delete_responses' and cancel_responses' payload: the operation, the id and the nested litellm_params
pub(crate) fn write_call(text: &str) -> Result<ResponsesLifecycleWriteCall, ConvertError> {
    let call = serde_json::from_str::<ResponsesLifecycleWriteCall>(text)
        .map_err(|source| ConvertError::Json { source })?;
    Ok(call)
}

// The flat compact payload; every field the call does not name is an optional request parameter.
#[derive(Debug, Deserialize)]
pub(crate) struct CompactPayload {
    pub(crate) model: String,
    pub(crate) input: ResponsesInput,
    #[serde(default)]
    pub(crate) instructions: Option<String>,
    #[serde(default)]
    pub(crate) previous_response_id: Option<String>,
    #[serde(default)]
    pub(crate) custom_llm_provider: Option<String>,
    #[serde(default)]
    pub(crate) api_key: Option<SecretString>,
    #[serde(default)]
    pub(crate) api_base: Option<String>,
    #[serde(default)]
    pub(crate) ssl_verify: Option<bool>,
    #[serde(default)]
    pub(crate) extra_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) extra_query: Option<Object>,
    #[serde(default)]
    pub(crate) extra_body: Option<Object>,
    #[serde(default)]
    pub(crate) timeout: Option<f64>,
    #[serde(default)]
    pub(crate) acompact_responses: Option<Json>,
    #[serde(flatten)]
    pub(crate) kwargs: IndexMap<String, Json>,
}

impl From<CompactPayload> for CompactResponsesCall {
    fn from(payload: CompactPayload) -> Self {
        Self {
            model: payload.model,
            input: payload.input,
            instructions: payload.instructions,
            previous_response_id: payload.previous_response_id,
            custom_llm_provider: payload.custom_llm_provider,
            api_key: payload.api_key,
            api_base: payload.api_base,
            ssl_verify: payload.ssl_verify,
            extra_headers: payload.extra_headers,
            extra_query: payload.extra_query,
            extra_body: payload.extra_body,
            timeout: payload.timeout,
            // LiteLLM's shared aiohttp session cannot cross into Rust; B158 refuses it on the Python side
            shared_session: None,
            kwargs: payload.kwargs,
            acompact_responses: payload.acompact_responses,
        }
    }
}

// compact_responses' payload: the named arguments and every optional request parameter as a kwarg
pub(crate) fn compact_call(text: &str) -> Result<CompactResponsesCall, ConvertError> {
    let payload = serde_json::from_str::<CompactPayload>(text)
        .map_err(|source| ConvertError::Json { source })?;
    Ok(CompactResponsesCall::from(payload))
}

// The provider Python would have decoded from the response id, which the id wins over the argument.
pub(crate) fn decoded_provider(response_id: &str, custom_llm_provider: Option<&str>) -> String {
    decode_response_id(response_id)
        .custom_llm_provider
        .flatten()
        .filter(|provider| !provider.is_empty())
        .or_else(|| custom_llm_provider.map(str::to_owned))
        .unwrap_or_default()
}

// The hidden params the Python result carries: LiteLLM stamps only the create answer, and the task sets this one from the JSON.
pub(crate) fn hidden_params(provider: &str) -> BTreeMap<String, String> {
    let mut hidden = BTreeMap::new();
    if !provider.is_empty() {
        hidden.insert(String::from("custom_llm_provider"), provider.to_owned());
    }
    hidden
}

// A buffered answer travels as the response and the hidden params LiteLLM stamps beside it.
#[derive(Serialize)]
pub(crate) struct ResponseAnswer<'answer> {
    pub(crate) response: &'answer ResponsesApiResponse,
    pub(crate) hidden_params: BTreeMap<String, String>,
}

// A compact answer whose body did not validate travels as the JSON the provider sent.
#[derive(Serialize)]
pub(crate) struct LaxAnswer {
    pub(crate) response: Json,
    pub(crate) hidden_params: BTreeMap<String, String>,
}
