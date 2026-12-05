use betterlite_anthropic::feature_flags::billing::{CLAUDE_CLI_PREFIX, CLAUDE_CODE_PREFIX};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;

use crate::classifier_message_text::asks::human_asks_newest_first;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::classifier_message_text::markers::MarkerPair;
use crate::classifier_message_text::text::message_text;
use crate::classifier_verdict::call::RequestKwargs;

use super::error::ClassifierContextError;
use super::images::{ClassifierGate, ImagePart, VisionSettings, image_parts};
use super::settings::ContextSettings;
use super::turn::{ContextTurn, context_turns_newest_first, prior_turns};

pub const DELEGATED_TASK_TEXT: &str = "The delegated task in the following agent_message.";
const CALLER_PROMPT_HEADER: &str = "\nCaller system prompt, quoted as task context:";
const PRIOR_TURNS_HEADER: &str = "\nRecent conversation (context only, do not classify these):";
const DEPTH_PREFIX: &str = "\nConversation so far: ~";
const DEPTH_SUFFIX: &str = " tokens across the request";
const CLASSIFY_HEADER: &str = "\nClassify this message:\n";
const CHARS_PER_TOKEN: usize = 4;
// the depth signal only reads this many turns to tell a conversation from a single turn
const DEPTH_SIGNAL_TURNS: usize = 2;

// everything one classifier call reads from the request, after B384's extraction and the config's bounds
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifierContext {
    pub user_payload: String,
    pub caller_system_prompt: Option<String>,
    pub prior_turns: Vec<ContextTurn>,
    pub has_prior_conversation: bool,
    pub opening_task: String,
    pub latest_follow_up: Option<String>,
    pub images: Vec<ImagePart>,
}

pub struct ContextRequest<'request> {
    pub prompt: &'request str,
    pub system_prompt: Option<&'request str>,
    pub request_kwargs: Option<&'request RequestKwargs>,
    pub messages: &'request [ChatMessage],
    pub markers: &'request [MarkerPair<'request>],
    pub encrypted_task: bool,
    pub settings: &'request ContextSettings,
    pub gate: ClassifierGate,
    pub vision: Option<&'request VisionSettings>,
}

pub fn build_context(
    request: &ContextRequest<'_>,
) -> Result<ClassifierContext, ClassifierContextError> {
    let bounds = bounded_turns(request)?;
    let caller_system_prompt = caller_constraints(request.system_prompt, request.request_kwargs);
    let prompt = if request.encrypted_task {
        DELEGATED_TASK_TEXT
    } else {
        request.prompt
    };
    let user_payload = user_payload(&UserPayload {
        prompt,
        system_prompt: caller_system_prompt.as_deref(),
        prior_turns: bounds.turns.as_slice(),
        messages: request.messages,
        has_prior_conversation: bounds.has_prior,
        label_roles: request.settings.include_assistant_turns,
    })?;
    let asks = task_asks(
        request.prompt,
        request.messages,
        request.markers,
        request.encrypted_task,
    )?;
    let images = image_parts(request.messages, request.gate, request.vision)?;
    Ok(ClassifierContext {
        user_payload,
        caller_system_prompt,
        prior_turns: bounds.turns,
        has_prior_conversation: bounds.has_prior,
        opening_task: asks.opening_task,
        latest_follow_up: asks.latest_follow_up,
        images,
    })
}

struct ContextBounds {
    turns: Vec<ContextTurn>,
    has_prior: bool,
}

// context_enabled and the two B384 scans it gates: prior turns, then the depth signal
fn bounded_turns(request: &ContextRequest<'_>) -> Result<ContextBounds, ClassifierTextError> {
    if request.messages.is_empty() || request.settings.window_size == 0 {
        return Ok(ContextBounds {
            turns: Vec::new(),
            has_prior: false,
        });
    }
    let turns = prior_turns(
        request.messages,
        Some(request.prompt),
        request.settings,
        request.markers,
    )?;
    let depth = context_turns_newest_first(
        request.messages,
        request.settings.include_assistant_turns,
        request.markers,
        DEPTH_SIGNAL_TURNS,
        None,
    )?;
    Ok(ContextBounds {
        turns,
        has_prior: depth.len() > 1,
    })
}

pub struct UserPayload<'payload> {
    pub prompt: &'payload str,
    pub system_prompt: Option<&'payload str>,
    pub prior_turns: &'payload [ContextTurn],
    pub messages: &'payload [ChatMessage],
    pub has_prior_conversation: bool,
    pub label_roles: bool,
}

// _build_classifier_user_payload: caller constraints, prior turns, depth, then the current ask
pub fn user_payload(payload: &UserPayload<'_>) -> Result<String, ClassifierTextError> {
    let tokens = cumulative_tokens(payload.messages)?;
    let mut parts: Vec<String> = Vec::new();
    if let Some(system_prompt) = payload.system_prompt.filter(|text| !text.is_empty()) {
        parts.push(CALLER_PROMPT_HEADER.to_owned());
        parts.push(system_prompt.to_owned());
    }
    if !payload.prior_turns.is_empty() {
        parts.push(PRIOR_TURNS_HEADER.to_owned());
        for (index, turn) in payload.prior_turns.iter().enumerate() {
            let number = index.saturating_add(1);
            let role = turn.role.as_str();
            let text = turn.text.as_str();
            if payload.label_roles {
                parts.push(format!("[{number}] {role}: {text}"));
            } else {
                parts.push(format!("[{number}] {text}"));
            }
        }
    }
    if payload.has_prior_conversation {
        parts.push(format!("{DEPTH_PREFIX}{tokens}{DEPTH_SUFFIX}"));
    }
    parts.push(format!("{CLASSIFY_HEADER}{}", payload.prompt));
    Ok(parts.join("\n"))
}

// _classifier_caller_constraints: Claude Code harness instructions are not task constraints
#[must_use]
pub fn caller_constraints(
    system_prompt: Option<&str>,
    request_kwargs: Option<&RequestKwargs>,
) -> Option<String> {
    if is_claude_code_request(request_kwargs) {
        return None;
    }
    system_prompt.map(str::to_owned)
}

// _classifier_caller_constraints reads the client prefix from litellm_metadata before metadata
fn is_claude_code_request(request_kwargs: Option<&RequestKwargs>) -> bool {
    let Some(kwargs) = request_kwargs else {
        return false;
    };
    for key in ["litellm_metadata", "metadata"] {
        let Some(Json::Object(metadata)) = kwargs.get(key) else {
            continue;
        };
        let Some(Json::Text(user_agent)) = metadata.get("user_agent") else {
            continue;
        };
        if user_agent.starts_with(CLAUDE_CLI_PREFIX) || user_agent.starts_with(CLAUDE_CODE_PREFIX) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAsks {
    pub opening_task: String,
    pub latest_follow_up: Option<String>,
}

// the opening and latest asks the capability classifier sends as its two task turns
pub fn task_asks(
    prompt: &str,
    messages: &[ChatMessage],
    markers: &[MarkerPair<'_>],
    encrypted_task: bool,
) -> Result<TaskAsks, ClassifierTextError> {
    if encrypted_task {
        return Ok(TaskAsks {
            opening_task: DELEGATED_TASK_TEXT.to_owned(),
            latest_follow_up: None,
        });
    }
    let asks = human_asks_newest_first(messages, markers)?;
    let opening_task = asks
        .last()
        .map_or_else(|| prompt.to_owned(), |ask| ask.text.clone());
    let latest_follow_up = if asks.len() > 1 {
        asks.first().map(|ask| ask.text.clone())
    } else {
        None
    };
    Ok(TaskAsks {
        opening_task,
        latest_follow_up,
    })
}

// the depth line counts every message's flattened text, tool turns and reminders included
fn cumulative_tokens(messages: &[ChatMessage]) -> Result<usize, ClassifierTextError> {
    let mut tokens = 0_usize;
    for message in messages {
        let text = message_text(message.content.as_ref())?;
        let chars = text.chars().count();
        tokens = tokens.saturating_add(chars.saturating_div(CHARS_PER_TOKEN));
    }
    Ok(tokens)
}
