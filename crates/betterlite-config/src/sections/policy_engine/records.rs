use serde::{Deserialize, Serialize};
use serde_with::{As, DefaultOnNull};

use super::error::PolicyEngineError;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    pub inherit: Option<String>,
    pub description: Option<String>,
    pub guardrails: Option<GuardrailsRecord>,
    pub condition: Option<ConditionRecord>,
    pub pipeline: Option<PipelineRecord>,
}

// LiteLLM's _parse_policy takes an add/remove mapping or, in the legacy form, a bare list of names to add
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "an add/remove mapping or a list of guardrail names"
)]
pub enum GuardrailsRecord {
    Legacy(Vec<String>),
    Lists(GuardrailLists),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuardrailLists {
    pub add: Option<Vec<String>>,
    pub remove: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionRecord {
    pub model: Option<ModelPatterns>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ModelPatterns {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineMode {
    PreCall,
    PostCall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineAction {
    Allow,
    Block,
    Next,
    ModifyResponse,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "RawPipeline")]
pub struct PipelineRecord {
    pub mode: PipelineMode,
    pub steps: Vec<StepRecord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPipeline {
    mode: Option<PipelineMode>,
    steps: Option<Vec<StepRecord>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "RawStep")]
pub struct StepRecord {
    pub guardrail: String,
    pub on_fail: PipelineAction,
    pub on_pass: PipelineAction,
    pub on_error: Option<PipelineAction>,
    pub pass_data: bool,
    pub modify_response_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    guardrail: String,
    on_fail: Option<PipelineAction>,
    on_pass: Option<PipelineAction>,
    on_error: Option<PipelineAction>,
    pass_data: Option<bool>,
    modify_response_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRecord {
    // _parse_attachment reads a missing policy as ""
    #[serde(default, deserialize_with = "As::<DefaultOnNull>::deserialize")]
    pub policy: String,
    pub scope: Option<String>,
    pub teams: Option<Vec<String>>,
    pub keys: Option<Vec<String>>,
    pub models: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub priority: Option<i32>,
    #[serde(default, deserialize_with = "As::<DefaultOnNull>::deserialize")]
    pub default: bool,
}

impl TryFrom<RawPipeline> for PipelineRecord {
    type Error = PolicyEngineError;

    fn try_from(raw: RawPipeline) -> Result<Self, PolicyEngineError> {
        let steps = raw.steps.unwrap_or_default();
        if steps.is_empty() {
            return Err(PolicyEngineError::NoSteps);
        }
        Ok(Self {
            mode: raw.mode.unwrap_or(PipelineMode::PreCall),
            steps,
        })
    }
}

impl From<RawStep> for StepRecord {
    fn from(raw: RawStep) -> Self {
        Self {
            guardrail: raw.guardrail,
            on_fail: raw.on_fail.unwrap_or(PipelineAction::Block),
            on_pass: raw.on_pass.unwrap_or(PipelineAction::Allow),
            on_error: raw.on_error,
            pass_data: raw.pass_data.unwrap_or(false),
            modify_response_message: raw.modify_response_message,
        }
    }
}
