use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::two_solver_classifier::config::ResponseFormat;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) function: Function,
    pub(super) task: Option<Task>,
    #[serde(default)]
    pub(super) mode: Option<ResponseFormat>,
    #[serde(default)]
    pub(super) reply: Option<Reply>,
    #[serde(default)]
    pub(super) config: Option<ConfigInput>,
    #[serde(default)]
    pub(super) efficient_model: Option<String>,
    #[serde(default)]
    pub(super) capable_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Function {
    Classify,
    ResponseFormat,
    SystemPrompt,
    Evaluate,
    ValidateConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Text {
        content: String,
    },
    Padded {
        content: String,
        pad: String,
        pad_len: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigInput {
    #[serde(default)]
    pub(super) efficient_tier: Option<String>,
    #[serde(default)]
    pub(super) capable_tier: Option<String>,
    #[serde(default)]
    pub(super) efficient_profile: Option<String>,
    #[serde(default)]
    pub(super) capable_profile: Option<String>,
    #[serde(default)]
    pub(super) harness: Option<String>,
    #[serde(default)]
    pub(super) efficient_profile_preset: Option<String>,
    #[serde(default)]
    pub(super) capable_profile_preset: Option<String>,
    #[serde(default)]
    pub(super) harness_preset: Option<String>,
    #[serde(default)]
    pub(super) max_quality_gap: Option<String>,
    #[serde(default)]
    pub(super) max_output_tokens: Option<i64>,
    #[serde(default)]
    pub(super) response_format: Option<ResponseFormat>,
    #[serde(default)]
    pub(super) calibration: Option<CalibrationInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CalibrationInput {
    pub(super) version: String,
    pub(super) prompt_version: String,
    pub(super) efficient: ProbabilityInput,
    pub(super) capable: ProbabilityInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbabilityInput {
    pub(super) slope: String,
    pub(super) intercept: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Fields {
    pub(super) classification: Option<Classification>,
    pub(super) response_format: Option<String>,
    pub(super) system_prompt: Option<String>,
    pub(super) decision: Option<DecisionOutcome>,
    pub(super) config: Option<ConfigOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum DecisionOutcome {
    Routed {
        tier: String,
        use_efficient: bool,
        efficient: String,
        capable: String,
        max_quality_gap: String,
        calibration_version: Option<String>,
        signals: Vec<String>,
        cause: RoutingDecisionCause,
    },
    Fallback {
        tier: String,
        signals: Vec<String>,
        cause: RoutingDecisionCause,
    },
    InvalidConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ConfigOutcome {
    Valid {
        efficient_tier: String,
        capable_tier: String,
        max_quality_gap: String,
        max_output_tokens: u32,
        response_format: ResponseFormat,
        calibration_version: Option<String>,
        profile_texts: Vec<String>,
    },
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub(super) prompt: String,
    #[serde(rename = "encrypted_task")]
    pub(super) encrypted: Option<Json>,
    pub(super) cost: Option<String>,
    #[serde(default)]
    pub(super) timeout: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Classification {
    pub(super) calls: Vec<Call>,
    pub(super) outcomes: Vec<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Leg {
    Chat,
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Call {
    pub(super) leg: Leg,
    pub(super) model: String,
    pub(super) messages: Option<Vec<ChatMessage>>,
    pub(super) response_format: Option<Json>,
    pub(super) input_items: Option<Vec<Json>>,
    pub(super) instructions: Option<String>,
    pub(super) text: Option<Json>,
    pub(super) max_tokens: Option<u32>,
    pub(super) max_output_tokens: Option<u32>,
    pub(super) timeout: u64,
    pub(super) stream: bool,
    pub(super) num_retries: u32,
    pub(super) disable_fallbacks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub(super) tier: String,
    pub(super) signals: Vec<String>,
    pub(super) cause: RoutingDecisionCause,
    pub(super) classifier_cost: Option<String>,
    pub(super) forecast: Option<Forecast>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Forecast {
    pub(super) efficient_p_solve: String,
    pub(super) capable_p_solve: String,
    pub(super) efficient: String,
    pub(super) capable: String,
    pub(super) max_quality_gap: String,
    pub(super) calibration_version: Option<String>,
}
