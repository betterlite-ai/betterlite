use betterlite_logging::python_json;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use indexmap::IndexMap;
use serde::Serialize;

use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_context::images::{ClassifierGate, ImagePart, VisionSettings, image_parts};
use crate::classifier_context::payload::{DELEGATED_TASK_TEXT, caller_constraints};
use crate::classifier_message_text::asks::human_asks_newest_first;
use crate::classifier_message_text::markers::MarkerPair;
use crate::classifier_verdict::call::RequestKwargs;

use super::error::TwoSolverError;

// LLMV2TaskContext: the caller's system prompt and every human ask, oldest first
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskContext {
    pub caller_constraints: Option<String>,
    pub task_and_follow_ups: Vec<String>,
    pub images: Vec<ImagePart>,
}

pub struct TaskRequest<'request> {
    pub prompt: &'request str,
    pub system_prompt: Option<&'request str>,
    pub request_kwargs: Option<&'request RequestKwargs>,
    pub messages: &'request [ChatMessage],
    pub markers: &'request [MarkerPair<'request>],
    pub encrypted_task: bool,
    pub gate: ClassifierGate,
    pub vision: Option<&'request VisionSettings>,
}

// _classify_with_llm_v2's task context, built from B330's scans
pub fn task_context(request: &TaskRequest<'_>) -> Result<TaskContext, ClassifierContextError> {
    Ok(TaskContext {
        caller_constraints: caller_constraints(request.system_prompt, request.request_kwargs),
        task_and_follow_ups: asks(request)?,
        images: image_parts(request.messages, request.gate, request.vision)?,
    })
}

// tuple(reversed(_iter_human_asks_newest_first(...))) or the prompt alone
fn asks(request: &TaskRequest<'_>) -> Result<Vec<String>, ClassifierContextError> {
    if request.encrypted_task {
        return Ok(vec![DELEGATED_TASK_TEXT.to_owned()]);
    }
    let mut newest_first = human_asks_newest_first(request.messages, request.markers)?;
    newest_first.reverse();
    if newest_first.is_empty() {
        return Ok(vec![request.prompt.to_owned()]);
    }
    Ok(newest_first.into_iter().map(|ask| ask.text).collect())
}

// json.dumps(LLMV2TaskContext) with Python's default separators and ASCII escapes
#[must_use]
pub fn user_payload(context: &TaskContext) -> String {
    let caller = context
        .caller_constraints
        .as_ref()
        .map_or(Json::Null, |text| Json::Text(text.clone()));
    let asks = Json::List(
        context
            .task_and_follow_ups
            .iter()
            .map(|text| Json::Text(text.clone()))
            .collect(),
    );
    let object = Json::Object(IndexMap::from([
        ("caller_constraints".to_owned(), caller),
        ("task_and_follow_ups".to_owned(), asks),
    ]));
    python_json::dumps(&object)
}

// the system rubric and the task JSON, with image parts after the text when the task carries images
pub fn messages(
    system_prompt: &str,
    context: &TaskContext,
) -> Result<Vec<ChatMessage>, TwoSolverError> {
    let task = user_payload(context);
    let user = if context.images.is_empty() {
        MessageContent::Text(task)
    } else {
        let mut parts = Vec::with_capacity(context.images.len().saturating_add(1));
        let encoded = serde_json::to_vec(&TextPart {
            kind: "text",
            text: &task,
        })?;
        parts.push(serde_json::from_slice(&encoded)?);
        for image in &context.images {
            let image_json = serde_json::to_vec(image)?;
            parts.push(serde_json::from_slice(&image_json)?);
        }
        MessageContent::Parts(parts)
    };
    Ok(vec![
        message(Role::System, MessageContent::Text(system_prompt.to_owned())),
        message(Role::User, user),
    ])
}

#[derive(Serialize)]
struct TextPart<'text> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'text str,
}

fn message(role: Role, content: MessageContent) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(content),
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}
