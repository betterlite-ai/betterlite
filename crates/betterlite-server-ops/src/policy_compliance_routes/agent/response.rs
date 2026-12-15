use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::MessageContent;
use serde::{Deserialize, Serialize};
use serde_with::{apply, rust::double_option};

#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct Usage {
    pub prompt_tokens: Option<Option<u64>>,
    pub completion_tokens: Option<Option<u64>>,
    pub total_tokens: Option<Option<u64>>,
    #[serde(flatten)]
    pub passthrough: JsonObject,
}

#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct Choice {
    pub index: Option<Option<i64>>,
    pub message: Option<Option<Message>>,
    pub finish_reason: Option<Option<String>>,
    #[serde(flatten)]
    pub passthrough: JsonObject,
}

#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct Message {
    pub role: Option<Option<String>>,
    pub content: Option<Option<MessageContent>>,
    pub refusal: Option<Option<String>>,
    pub tool_calls: Option<Option<Vec<ToolCall>>>,
    pub function_call: Option<Option<Function>>,
    #[serde(flatten)]
    pub passthrough: JsonObject,
}

#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct ToolCall {
    pub id: Option<Option<String>>,
    #[serde(rename = "type")]
    pub kind: Option<Option<String>>,
    pub function: Option<Option<Function>>,
    #[serde(flatten)]
    pub passthrough: JsonObject,
}

#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct Function {
    pub name: Option<Option<String>>,
    pub arguments: Option<Option<String>>,
    #[serde(flatten)]
    pub passthrough: JsonObject,
}
