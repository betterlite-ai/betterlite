use super::extract_reasoning;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::python_json::dumps;
use betterlite_models::decisions::Json as Parameters;
use betterlite_openai::chat::choice_finish_reason;
use betterlite_openai::chat_choices::reply::{self, ResponseReply, TransformResponseError};
use betterlite_openai::chat_choices::wire::{
    ChoiceLogprobs, DeltaFunction, DeltaFunctionCall, ProviderField,
};
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::embedding::reply_error::reply_error;
use betterlite_openai::threads::records::MessageImageUrl;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::reasoning_fields::content_split::parse_content_for_reasoning;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::Number;
use std::mem;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error(transparent)]
    Parent(#[from] TransformResponseError),
    #[error("invalid Moonshot chat reply")]
    Shape(#[from] serde_json::Error),
    #[error("Moonshot response error ({status_code})")]
    Response { status_code: u16, message: String },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Reply {
    pub choices: Vec<Choice>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Choice {
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_specific_fields: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<Logprobs>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Logprobs {
    Tokens(ChoiceLogprobs),
    List(Vec<Json>),
    Text(String),
    Number(Number),
    Bool(bool),
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Image {
    pub index: Option<i64>,
    #[serde(rename = "type")]
    pub kind: String,
    pub image_url: MessageImageUrl,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Message {
    pub role: Option<String>,
    pub content: Option<String>,
    pub function_call: Option<DeltaFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<Object>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Vec<Object>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Image>>,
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
    if let Some(failure) = reply_error(&decoded) {
        let message = match decoded
            .pointer("/error/message")
            .filter(|value| value.is_object())
        {
            Some(value) => dumps(&serde_json::from_value(value.clone())?),
            None => failure
                .message
                .unwrap_or_else(|| "Error in response object".to_owned()),
        };
        return Err(ReplyError::Response {
            status_code: failure.status,
            message,
        });
    }
    // The compatible ChatResponse type cannot carry reasoning_content or arbitrary message fields.
    let mut response: Reply = serde_json::from_value(decoded)?;
    response.metadata.insert(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    );
    for (index, choice) in response.choices.iter_mut().enumerate() {
        choice.convert(index, identifier)?;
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
    fn convert(&mut self, index: usize, identifier: fn() -> Uuid) -> Result<(), serde_json::Error> {
        let Some(message) = &mut self.message else {
            return Ok(());
        };
        self.index = Some(index);
        message.convert(identifier);
        if let Some(calls) = &mut message.tool_calls {
            repair_parallel_calls(calls)?;
        }
        let mut fields = mem::take(&mut self.metadata);
        // Serde's flatten captures the skipped provider index alongside unknown keys.
        fields.shift_remove("index");
        if let Some(enhancements) = fields
            .get("enhancements")
            .filter(|value| !matches!(value, Json::Null))
        {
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
        Ok(())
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
            let default_kind = if matches!(call.metadata.get("custom"), None | Some(Json::Null)) {
                "function"
            } else {
                "custom"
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
        for (index, image) in (0_i64..).zip(self.images.iter_mut().flatten()) {
            image.index.get_or_insert(index);
        }
        let mut fields = self.provider_specific_fields.take().unwrap_or_default();
        self.metadata.shift_remove("reasoning_items");
        let extra = mem::take(&mut self.metadata);
        if let Some(blocks) = extra
            .get("thinking_blocks")
            .filter(|value| !matches!(value, Json::Null))
        {
            self.metadata
                .insert("thinking_blocks".to_owned(), blocks.clone());
        }
        fields.extend(extra);
        self.provider_specific_fields = (!fields.is_empty()).then_some(fields);
    }
}

#[derive(Deserialize)]
struct ParallelCall {
    tool_uses: Vec<ToolUse>,
}

#[derive(Deserialize)]
struct ToolUse {
    recipient_name: String,
    parameters: Parameters,
}

impl ToolUse {
    fn into_call(self, id: &str, offset: usize) -> ToolCall {
        let recipient = self.recipient_name;
        let name = recipient.strip_prefix("functions.").unwrap_or(&recipient);
        ToolCall {
            id: Some(format!("{id}_{offset}")),
            kind: Some("function".to_owned()),
            function: Some(DeltaFunction {
                name: Some(name.to_owned()),
                arguments: dumps(&self.parameters),
            }),
            metadata: Object::new(),
        }
    }
}

// Defer replacements until every function's arguments parse. Invalid JSON cancels the entire repair.
fn repair_parallel_calls(calls: &mut Vec<ToolCall>) -> Result<(), serde_json::Error> {
    let mut replacements = Vec::new();
    for (position, call) in calls.iter().enumerate() {
        let Some(function) = &call.function else {
            continue;
        };
        if serde_json::from_str::<IgnoredAny>(&function.arguments).is_err() {
            return Ok(());
        }
        if function.name.as_deref() != Some("multi_tool_use.parallel") {
            continue;
        }
        let parallel: ParallelCall = serde_json::from_str(&function.arguments)?;
        if parallel.tool_uses.is_empty() {
            continue;
        }
        let id = call.id.as_deref().unwrap_or_default();
        let expanded: Vec<_> = parallel
            .tool_uses
            .into_iter()
            .enumerate()
            .map(|(offset, item)| item.into_call(id, offset))
            .collect();
        replacements.push((position, expanded));
    }
    for (position, expanded) in replacements.into_iter().rev() {
        calls.splice(position..=position, expanded);
    }
    Ok(())
}
