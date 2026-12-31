pub mod content;
pub mod deployment;
pub mod execution;
pub mod provider_error;
pub mod response;

use crate::chat::execution::ChatError;
use crate::chat::response::ChatResponse;
use crate::embedding::EmbeddingResponse;
use crate::text_completion_execution::http::headers::TextHeaders;
use crate::text_completion_policy::reply::mapped_finish_reason;
use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_config::sections::mock_response::selection::{MockPermission, MockPlan};
use betterlite_config::sections::mock_response::{MockResponse, MockToolCall, UsageDefaults};
use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use serde_with::skip_serializing_none;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RequestError {
    #[error("the request body is not a valid chat completion request: {source}")]
    Body {
        #[source]
        source: serde_json::Error,
    },
    #[error("betterlite does not support the {name} request parameter yet")]
    Unsupported { name: String },
    #[error("the {name} request parameter has the wrong type")]
    FieldType { name: &'static str },
}
pub type MockChatBuilder =
    fn(&MockPlan<'_>, UsageDefaults, &str, &str, u64) -> Result<ChatResponse, MockError>;
pub type MockEmbeddingBuilder =
    fn(Option<&MockResponse>, &str) -> Result<EmbeddingResponse, MockError>;
#[derive(Debug, Clone, Default)]
pub struct MockSettings {
    pub responses: BTreeMap<String, MockResponse>,
    // the model ids whose deployment sets litellm_params.mock_timeout, beside its mock response
    pub mock_timeouts: BTreeSet<String>,
    pub usage: UsageDefaults,
    pub permission: MockPermission,
}
// the shared failure classifier maps this status to LiteLLM's type and code; no provider was called
#[must_use]
pub fn mock_failure(error: MockError) -> ChatError {
    if error == MockError::Timeout {
        return ChatError::Timeout;
    }
    ChatError::Provider {
        response: Box::new(UpstreamResponse {
            status: error.status().unwrap_or(500),
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    }
}
// LiteLLM's Choices maps a given finish_reason and keeps the raw value when the mapping changed it
#[must_use]
pub fn choice_finish_reason(raw: Option<&str>) -> (String, BTreeMap<String, Value>) {
    let Some(given) = raw else {
        return (String::from("stop"), BTreeMap::new());
    };
    let mapped = mapped_finish_reason(given);
    let native = (mapped != given).then(|| {
        BTreeMap::from([(
            String::from("native_finish_reason"),
            Value::String(given.to_owned()),
        )])
    });
    (mapped.to_owned(), native.unwrap_or_default())
}
#[skip_serializing_none]
#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatRequest {
    pub model: Option<String>,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub stream: bool,
    pub stream_options: Option<StreamOptions>,
    // The proxy assembles usage itself and needs every usage update before the stream ends.
    #[serde(skip)]
    pub retain_stream_usage: bool,
    // The text route's resolved headers for this attempt; credentials never enter the chat JSON.
    #[serde(skip)]
    pub text_headers: Option<Arc<TextHeaders>>,
    pub temperature: Option<Number>,
    pub top_p: Option<Number>,
    pub presence_penalty: Option<Number>,
    pub frequency_penalty: Option<Number>,
    #[serde(rename = "n")]
    pub choice_count: Option<u32>,
    pub max_tokens: Option<u32>,
    pub max_completion_tokens: Option<u32>,
    pub seed: Option<i64>,
    pub stop: Option<Stop>,
    pub logprobs: Option<bool>,
    pub top_logprobs: Option<u32>,
    pub user: Option<String>,
    pub service_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub tools: Option<Vec<Tool>>,
    pub tool_choice: Option<ToolChoice>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<ResponseFormat>,
    // the router reads these fallback overrides itself and never forwards them
    #[serde(default, skip_serializing)]
    pub fallbacks: Option<Vec<FallbackChainEntry>>,
    #[serde(default, skip_serializing)]
    pub context_window_fallbacks: Option<Vec<FallbackChainEntry>>,
    #[serde(default, skip_serializing)]
    pub content_policy_fallbacks: Option<Vec<FallbackChainEntry>>,
    // an absent or null disable_fallbacks leaves fallbacks on
    #[serde(default, skip_serializing)]
    pub disable_fallbacks: Option<bool>,
    // parameters betterlite does not model: LiteLLM forwards unknown ones and filters the OpenAI ones it knows
    #[serde(flatten, serialize_with = "crate::request::serialize_passthrough")]
    pub passthrough: IndexMap<String, Value>,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StreamOptions {
    // absent stays absent, so the proxy's usage policy can tell an omitted choice from an explicit false
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_usage: Option<bool>,
}

// LiteLLM strips a client mock field before it reads it, so a denied field is never decoded
pub fn client_mock(
    fields: &IndexMap<String, Value>,
    permission: MockPermission,
) -> Result<(Option<MockResponse>, Option<Vec<MockToolCall>>), serde_json::Error> {
    let (response, tool_calls) = (fields.get("mock_response"), fields.get("mock_tool_calls"));
    if !permission.allow_client_mock_response {
        for field in ["mock_response", "mock_tool_calls"] {
            if fields.contains_key(field) {
                tracing::warn!(
                    field,
                    "a client-supplied mock field is stripped; set allow_client_mock_response on the key or team metadata to keep it"
                );
            }
        }
        return Ok((None, None));
    }
    Ok((decode(response)?, decode(tool_calls)?))
}
fn decode<T>(value: Option<&Value>) -> Result<Option<T>, serde_json::Error>
where
    T: DeserializeOwned,
{
    value
        .filter(|raw| !raw.is_null())
        .map(|raw| {
            let mut owned = raw.clone();
            encode_arguments(&mut owned);
            serde_json::from_value(owned)
        })
        .transpose()
}
// Function json-encodes an object arguments or parameters value, and a tool call ignores keys betterlite does not model
fn encode_arguments(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if let Some(Value::Object(function)) = object.get_mut("function") {
                let given = function
                    .remove("arguments")
                    .filter(|given| !given.is_null())
                    .or_else(|| function.remove("parameters").filter(Value::is_object));
                let text = given.map_or_else(String::new, |raw| {
                    raw.as_str()
                        .map_or_else(|| raw.to_string(), ToOwned::to_owned)
                });
                function.retain(|key, _| key.as_str() == "name");
                function.insert(String::from("arguments"), Value::String(text));
            }
            if object.contains_key("function") {
                object.retain(|key, _| matches!(key.as_str(), "id" | "type" | "function"));
            }
            object.values_mut().for_each(encode_arguments);
        }
        Value::Array(values) => values.iter_mut().for_each(encode_arguments),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}
// LiteLLM strips the provider prefix before mock_completion receives the model
pub(crate) fn mock_model(litellm_model: &str) -> &str {
    litellm_model
        .split_once('/')
        .map_or(litellm_model, |(_, model)| model)
}
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
    Function,
}
#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: Option<MessageContent>,
    pub name: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub tool_call_id: Option<String>,
    // message fields betterlite does not model, such as cache_control or audio, which LiteLLM forwards
    #[serde(flatten)]
    pub passthrough: IndexMap<String, Value>,
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ContentPart {
    #[serde(rename = "type")]
    pub kind: String,
    // the fields of text, image, audio and file parts, which LiteLLM forwards as sent
    #[serde(flatten)]
    pub fields: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Stop {
    One(String),
    Many(Vec<String>),
}

#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: Option<FunctionDefinition>,
    // fields of the other tool types, such as custom or web search tools
    #[serde(flatten)]
    pub passthrough: IndexMap<String, Value>,
}

// parameters is a caller's JSON schema, free-form by definition
#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<Value>,
    pub strict: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ToolChoice {
    Mode(String),
    Named(NamedToolChoice),
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NamedToolChoice {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionName,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FunctionName {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
    // the keys ChatCompletionMessageToolCall keeps beyond these three, such as a v2 Cohere call's index
    #[serde(flatten, default)]
    pub passthrough: IndexMap<String, Value>,
}

// the proxy drops a null Function.name on the way out, so an absent name writes no key
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct FunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub arguments: String,
}

// json_schema carries a caller's JSON schema, free-form by definition
#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ResponseFormat {
    #[serde(rename = "type")]
    pub kind: String,
    pub json_schema: Option<Value>,
}

mod tests;
