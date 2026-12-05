use betterlite_openai::chat::ChatMessage;
use betterlite_router::classifier_context::error::ClassifierContextError;
use betterlite_router::classifier_context::images::{ClassifierGate, ImagePart, VisionSettings};
use betterlite_router::classifier_context::payload::{ContextRequest, build_context};
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_router::classifier_message_text::markers::{DEFAULT_REMINDER_MARKERS, MarkerPair};
use betterlite_router::classifier_verdict::call::RequestKwargs;
use serde::{Deserialize, Serialize};

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkerInput {
    pub open: String,
    pub close: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisionInput {
    pub enabled: bool,
    pub max_images: usize,
    pub model: String,
    pub model_declares_vision_support: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputBody {
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub request_kwargs: Option<RequestKwargs>,
    #[serde(default)]
    pub reminder_markers: Option<Vec<MarkerInput>>,
    #[serde(default)]
    pub vision: Option<VisionInput>,
    #[serde(default)]
    pub classifier_context_window_size: Option<usize>,
    #[serde(default)]
    pub classifier_context_budget_chars: Option<usize>,
    #[serde(default)]
    pub classifier_context_per_turn_chars: Option<usize>,
    #[serde(default)]
    pub classifier_context_include_assistant_turns: Option<bool>,
}

// the box keeps the probe enum's largest variant small enough for clippy large_enum_variant
pub type Input = Box<InputBody>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fields {
    pub user_payload: String,
    pub caller_system_prompt: Option<String>,
    pub opening_task: String,
    pub latest_follow_up: Option<String>,
    pub images: Vec<ImagePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let settings = context_settings(input);
    let markers = reminder_markers(input);
    let vision = vision_settings(input);
    let context = build_context(&ContextRequest {
        prompt: input.prompt.as_str(),
        system_prompt: input.system_prompt.as_deref(),
        request_kwargs: input.request_kwargs.as_ref(),
        messages: input.messages.as_slice(),
        markers: markers.as_slice(),
        encrypted_task: false,
        settings: &settings,
        gate: ClassifierGate::CallsLlm,
        vision: vision.as_ref(),
    })
    .map_err(|error| invalid_request(&error))?;
    let fields = Fields {
        user_payload: context.user_payload,
        caller_system_prompt: context.caller_system_prompt,
        opening_task: context.opening_task,
        latest_follow_up: context.latest_follow_up,
        images: context.images,
    };
    Ok(ProbeOutput::ClassifierContext(Output(Box::new(fields))))
}

// a case's reminder markers when it declares any, B384's defaults otherwise
fn reminder_markers(input: &Input) -> Vec<MarkerPair<'_>> {
    let configured: Option<Vec<MarkerPair<'_>>> = input
        .reminder_markers
        .as_ref()
        .filter(|pairs| !pairs.is_empty())
        .map(|pairs| {
            pairs
                .iter()
                .map(|pair| MarkerPair {
                    open: pair.open.as_str(),
                    close: pair.close.as_str(),
                })
                .collect()
        });
    configured.unwrap_or_else(|| DEFAULT_REMINDER_MARKERS.to_vec())
}

fn vision_settings(input: &Input) -> Option<VisionSettings> {
    input.vision.as_ref().map(|vision| VisionSettings {
        enabled: vision.enabled,
        max_images: vision.max_images,
        model_declares_vision_support: vision.model_declares_vision_support,
    })
}

fn context_settings(input: &Input) -> ContextSettings {
    let defaults = ContextSettings::default();
    ContextSettings {
        window_size: input
            .classifier_context_window_size
            .unwrap_or(defaults.window_size),
        budget_chars: input
            .classifier_context_budget_chars
            .unwrap_or(defaults.budget_chars),
        per_turn_chars: input.classifier_context_per_turn_chars,
        include_assistant_turns: input
            .classifier_context_include_assistant_turns
            .unwrap_or(defaults.include_assistant_turns),
    }
}

fn invalid_request(error: &ClassifierContextError) -> OperationError {
    OperationError::InvalidRequest {
        message: error.to_string(),
    }
}
