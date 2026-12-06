use serde::{Deserialize, Serialize};

use self::resolve::router_config;
use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::sections::Section;

mod resolve;
mod tests;

const PATH_ROOT: &str = "litellm_params.complexity_router_config";

// ComplexityRouterConfig's declaration defaults for the three keys this section reads
pub const DEFAULT_CLASSIFIER_TYPE: ClassifierType = ClassifierType::Heuristic;
pub const DEFAULT_CLASSIFIER_FALLBACK: ClassifierFallback = ClassifierFallback::Heuristic;

// ClassifierLLMConfig's and ClassifierVisionConfig's declaration defaults
pub const DEFAULT_TIMEOUT_MS: u64 = 3000;
pub const DEFAULT_CIRCUIT_BREAKER_ENABLED: bool = true;
pub const DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECONDS: f64 = 30.0;
pub const DEFAULT_VISION_ENABLED: bool = false;
pub const DEFAULT_VISION_MAX_IMAGES: usize = 1;

// ComplexityRouterConfig.classifier_type; the nine kinds LiteLLM accepts
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierType {
    #[default]
    Heuristic,
    HeuristicV2,
    Llm,
    Capability,
    LlmV2,
    Custom,
    HeuristicFirst,
    Hybrid,
    Jev,
}

impl ClassifierType {
    // LLM_CLASSIFIER_TYPES: the kinds that call classifier_llm_config.model
    #[must_use]
    pub const fn uses_llm(self) -> bool {
        matches!(
            self,
            Self::Llm | Self::Capability | Self::LlmV2 | Self::HeuristicFirst | Self::Hybrid
        )
    }
}

// ComplexityRouterConfig.classifier_fallback
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierFallback {
    #[default]
    Heuristic,
    DefaultModel,
}

// REASONING_EFFORT: the values a classifier call may set as its reasoning effort
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningEffort {
    #[serde(rename = "none")]
    NoReasoning,
    #[serde(rename = "minimal")]
    Minimal,
    #[serde(rename = "low")]
    Low,
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "high")]
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    #[serde(rename = "max")]
    Max,
}

impl ReasoningEffort {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NoReasoning => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

// ClassificationRubric: which calibration examples the built-in classifier rubric carries
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rubric {
    Legacy,
    Agentic,
    Chat,
    Business,
}

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(default)]
    complexity_router_config: Option<RawRouterConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct RawRouterConfig {
    #[serde(default)]
    classifier_type: Option<String>,
    #[serde(default)]
    classifier_llm_config: Option<RawLlmConfig>,
    #[serde(default)]
    classifier_fallback: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawLlmConfig {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    vision: Option<RawVisionConfig>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    timeout_ms: Option<RawNumber>,
    #[serde(default)]
    circuit_breaker_enabled: Option<RawFlag>,
    #[serde(default)]
    circuit_breaker_cooldown_seconds: Option<RawNumber>,
    #[serde(default)]
    classification_rubric: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawVisionConfig {
    #[serde(default)]
    enabled: Option<RawFlag>,
    #[serde(default)]
    max_images: Option<RawNumber>,
}

// a bool arrives as a literal or an os.environ reference the proxy resolves before pydantic reads it
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawFlag {
    Literal(bool),
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub classifier_type: ClassifierType,
    pub classifier_llm_config: Option<LlmConfig>,
    pub classifier_fallback: ClassifierFallback,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            classifier_type: DEFAULT_CLASSIFIER_TYPE,
            classifier_llm_config: None,
            classifier_fallback: DEFAULT_CLASSIFIER_FALLBACK,
        }
    }
}

// ClassifierLLMConfig: one router's classifier model and the safeguards around calling it
#[derive(Debug, Clone, PartialEq)]
pub struct LlmConfig {
    pub model: String,
    pub vision: VisionConfig,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub timeout_ms: u64,
    pub circuit_breaker_enabled: bool,
    pub circuit_breaker_cooldown_seconds: f64,
    pub classification_rubric: Option<Rubric>,
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisionConfig {
    pub enabled: bool,
    pub max_images: usize,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_VISION_ENABLED,
            max_images: DEFAULT_VISION_MAX_IMAGES,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    // index-aligned with model_list; None when the deployment configures no router config at all
    pub deployments: Vec<Option<Config>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            deployments.push(
                deployment
                    .litellm_params
                    .complexity_router_config
                    .map(|raw| router_config(raw, index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings { deployments })
    }
}
