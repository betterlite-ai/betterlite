use super::extract_reasoning;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::chat::choice_finish_reason;
use betterlite_openai::chat_choices::reply::{self, ResponseReply, TransformResponseError};
use betterlite_openai::chat_choices::wire::{DeltaFunction, ProviderField};
use betterlite_openai::compatible_wire::LogInput;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::reasoning_fields::content_split::parse_content_for_reasoning;
use serde::{Deserialize, Serialize};
use std::mem;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error(transparent)]
    Parent(#[from] TransformResponseError),
    #[error("invalid Moonshot chat reply")]
    Shape(#[from] serde_json::Error),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub choices: Vec<Choice>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Choice {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_specific_fields: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<Json>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Message {
    pub role: Option<String>,
    pub content: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub provider_specific_fields: Option<Object>,
    #[serde(default, rename = "reasoning_content", skip_serializing)]
    pub raw_reasoning: ProviderField,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ToolCall {
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<DeltaFunction>,
    #[serde(flatten)]
    pub metadata: Object,
}

pub fn transform_response(
    raw: &ResponseReply<'_>,
    log: &mut LogContext<'_, '_>,
    input: LogInput,
    identifier: fn() -> Uuid,
) -> Result<Reply, ReplyError> {
    let decoded =
        reply::transform_response(raw, log.state, log.env, input, |value, _, _| Ok(value))?;
    // The compatible ChatResponse type cannot carry reasoning_content or arbitrary message fields.
    let mut response: Reply = serde_json::from_value(decoded)?;
    response.metadata.insert(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    );
    for (index, choice) in response.choices.iter_mut().enumerate() {
        choice.convert(index, identifier);
    }
    for choice in &mut response.choices {
        let Some(message) = &mut choice.message else {
            continue;
        };
        let Some(text) = message.content.as_deref() else {
            continue;
        };
        let (reasoning, answer) = extract_reasoning(text);
        if let Some(thought) = reasoning.filter(|value| !value.is_empty()) {
            message.reasoning_content = Some(thought.to_owned());
            message.content = Some(answer.to_owned());
        }
    }
    Ok(response)
}

impl Choice {
    fn convert(&mut self, index: usize, identifier: fn() -> Uuid) {
        let Some(message) = &mut self.message else {
            return;
        };
        self.index = Some(index);
        message.convert(identifier);
        let mut fields = mem::take(&mut self.metadata);
        if let Some(enhancements) = fields.get("enhancements") {
            self.metadata
                .insert("enhancements".to_owned(), enhancements.clone());
        }
        let details = fields
            .get("finish_details")
            .and_then(Json::as_str)
            .filter(|text| !text.is_empty());
        let mut reason = self.finish_reason.as_deref().or(details).unwrap_or("stop");
        if reason == "stop" && message.tool_calls.is_some() {
            reason = "tool_calls";
        }
        let (mapped, native) = choice_finish_reason(Some(reason));
        if !native.is_empty() {
            let original = Json::Text(reason.to_owned());
            fields.insert("native_finish_reason".to_owned(), original);
        }
        self.finish_reason = Some(mapped);
        self.provider_specific_fields = Some(fields);
    }
}

impl Message {
    fn convert(&mut self, identifier: fn() -> Uuid) {
        if self.role.as_deref().is_none_or(str::is_empty) {
            self.role = Some("assistant".to_owned());
        }
        self.tool_calls = self.tool_calls.take().filter(|calls| !calls.is_empty());
        for call in self.tool_calls.iter_mut().flatten() {
            call.id.get_or_insert_with(|| identifier().to_string());
            let default_kind = if call.metadata.contains_key("custom") {
                "custom"
            } else {
                "function"
            };
            call.kind.get_or_insert_with(|| default_kind.to_owned());
        }
        // An explicit null suppresses both the reasoning alias and the inherited think-tag fallback.
        match mem::take(&mut self.raw_reasoning) {
            ProviderField::Text(text) => self.reasoning_content = Some(text),
            ProviderField::Null => {}
            ProviderField::Absent => {
                if let Some(value) = self.metadata.get("reasoning") {
                    self.reasoning_content = value.as_str().map(str::to_owned);
                } else {
                    (self.reasoning_content, self.content) =
                        parse_content_for_reasoning(self.content.as_deref());
                }
            }
        }
        self.collect_fields();
    }

    fn collect_fields(&mut self) {
        let mut fields = self.provider_specific_fields.take().unwrap_or_default();
        for (name, value) in mem::take(&mut self.metadata) {
            match name.as_str() {
                "function_call" | "audio" | "annotations" | "images" => {
                    self.metadata.insert(name, value);
                }
                "thinking_blocks" => {
                    self.metadata.insert(name.clone(), value.clone());
                    fields.insert(name, value);
                }
                _ => {
                    fields.insert(name, value);
                }
            }
        }
        self.provider_specific_fields = (!fields.is_empty()).then_some(fields);
    }
}
