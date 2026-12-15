use super::extract_reasoning;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::chat_choices::choices::{ChoicesError, transform_choices};
use betterlite_openai::chat_choices::reply::{self, ResponseReply, TransformResponseError};
use betterlite_openai::chat_choices::wire::ReplyChoice;
use betterlite_openai::compatible_wire::LogInput;
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    #[error(transparent)]
    Parent(#[from] TransformResponseError),
    #[error(transparent)]
    Choices(#[from] ChoicesError),
    #[error("invalid Moonshot chat reply")]
    Shape(#[from] serde_json::Error),
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<ReplyChoice>,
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
    pub message: Option<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(flatten)]
    pub metadata: Object,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Message {
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(flatten)]
    pub metadata: Object,
}

pub fn transform_response(
    raw: &ResponseReply<'_>,
    log: LogContext<'_, '_>,
    input: LogInput,
    identifier: fn() -> Uuid,
) -> Result<Reply, ReplyError> {
    let decoded =
        reply::transform_response(raw, log.state, log.env, input, |value, _, _| Ok(value))?;
    let source = Completion::deserialize(&decoded)?;
    let choices = transform_choices(&source.choices, false, None, identifier)?;
    // The GPT choice projection does not carry the full envelope or all provider metadata.
    let mut response: Reply = serde_json::from_value(decoded)?;
    response.metadata.insert(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    );
    for (choice, converted) in response.choices.iter_mut().zip(choices) {
        let Some(message) = &mut choice.message else {
            continue;
        };
        choice.finish_reason = Some(converted.finish_reason);
        message.content = converted.message.content;
        message.reasoning_content = converted.message.reasoning_content;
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
