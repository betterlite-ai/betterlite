use std::time::Duration;

use betterlite_config::sections::llm_classifier as section;

use crate::classifier_context::images::{ClassifierGate, VisionSettings};
use crate::classifier_context::settings::ContextSettings;
use crate::classifier_verdict::prompt::{
    built_in_tier_prompt, classification_system_prompt, custom_tier_prompt,
};
use crate::classifier_verdict::response_format::{
    TierClassificationFormat, tier_classification_format,
};
use crate::classifier_verdict::rubric::ClassificationRubric;
use crate::complexity_scoring::config::TierBoundaries;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::active_tier;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::TierSet;

use super::error::ClassifierError;

// everything one router's classifier needs, resolved once from its config and its tier set
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub classifier_type: ClassifierKind,
    pub classifier_fallback: ClassifierFallback,
    pub llm: Option<LlmSettings>,
    pub heuristic_first_max_tier: Option<Tier>,
    pub hybrid_boundary_margin: Option<f64>,
    pub tier_set: TierSet,
    pub boundaries: TierBoundaries,
    pub context: ContextSettings,
    pub vision: VisionSettings,
    pub gate: ClassifierGate,
    pub circuit_cooldown_seconds: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlmSettings {
    pub model: String,
    pub system_prompt: String,
    pub response_format: TierClassificationFormat,
    pub reasoning_effort: Option<String>,
    pub timeout: Duration,
}

pub struct SettingsInputs<'input> {
    pub classifier: &'input section::Config,
    pub tiers: &'input TierSet,
    pub boundaries: TierBoundaries,
    pub heuristic_first_max_tier: Option<&'input str>,
    pub hybrid_boundary_margin: Option<f64>,
    pub classification_prompt: Option<&'input str>,
    pub classification_examples: Option<&'input str>,
    pub context: ContextSettings,
    pub model_declares_vision_support: bool,
}

impl From<section::ClassifierType> for ClassifierKind {
    fn from(value: section::ClassifierType) -> Self {
        match value {
            section::ClassifierType::Heuristic => Self::Heuristic,
            section::ClassifierType::HeuristicV2 => Self::HeuristicV2,
            section::ClassifierType::Llm => Self::Llm,
            section::ClassifierType::Capability => Self::Capability,
            section::ClassifierType::LlmV2 => Self::LlmV2,
            section::ClassifierType::Custom => Self::Custom,
            section::ClassifierType::HeuristicFirst => Self::HeuristicFirst,
            section::ClassifierType::Hybrid => Self::Hybrid,
            section::ClassifierType::Jev => Self::Jev,
        }
    }
}

impl From<section::ClassifierFallback> for ClassifierFallback {
    fn from(value: section::ClassifierFallback) -> Self {
        match value {
            section::ClassifierFallback::Heuristic => Self::Heuristic,
            section::ClassifierFallback::DefaultModel => Self::DefaultModel,
        }
    }
}

impl From<section::Rubric> for ClassificationRubric {
    fn from(value: section::Rubric) -> Self {
        match value {
            section::Rubric::Legacy => Self::Legacy,
            section::Rubric::Agentic => Self::Agentic,
            section::Rubric::Chat => Self::Chat,
            section::Rubric::Business => Self::Business,
        }
    }
}

impl Settings {
    pub fn resolve(input: &SettingsInputs<'_>) -> Result<Self, ClassifierError> {
        let classifier_type = ClassifierKind::from(input.classifier.classifier_type);
        let classifier_fallback = ClassifierFallback::from(input.classifier.classifier_fallback);
        let configured = input.classifier.classifier_llm_config.as_ref();
        let llm = configured.map(|llm| llm_settings(llm, input)).transpose()?;
        let heuristic_first_max_tier = input
            .heuristic_first_max_tier
            .map(|name| active_tier(input.tiers, name))
            .transpose()?;
        let vision = match configured {
            Some(llm) => VisionSettings {
                enabled: llm.vision.enabled,
                max_images: llm.vision.max_images,
                model_declares_vision_support: input.model_declares_vision_support,
            },
            None => VisionSettings::default(),
        };
        let gate = if classifier_type.uses_llm() && llm.is_some() {
            ClassifierGate::CallsLlm
        } else {
            ClassifierGate::DoesNotCallLlm
        };
        let circuit_cooldown_seconds = configured
            .filter(|llm| classifier_type.uses_llm() && llm.circuit_breaker_enabled)
            .map(|llm| llm.cooldown_seconds);
        Ok(Self {
            classifier_type,
            classifier_fallback,
            llm,
            heuristic_first_max_tier,
            hybrid_boundary_margin: input.hybrid_boundary_margin,
            tier_set: input.tiers.clone(),
            boundaries: input.boundaries,
            context: input.context,
            vision,
            gate,
            circuit_cooldown_seconds,
        })
    }
}

fn llm_settings(
    llm: &section::LlmConfig,
    input: &SettingsInputs<'_>,
) -> Result<LlmSettings, ClassifierError> {
    let window = u64::try_from(input.context.window_size).unwrap_or(u64::MAX);
    Ok(LlmSettings {
        model: llm.model.clone(),
        system_prompt: system_prompt(llm, input, window)?,
        response_format: tier_classification_format(&input.tiers.wire_labels()),
        reasoning_effort: llm.reasoning_effort.map(|effort| effort.name().to_owned()),
        timeout: Duration::from_millis(u64::try_from(llm.timeout_ms).unwrap_or(0)),
    })
}

// _build_classifier_system_prompt: custom tiers first, then an operator prompt, then the built-in rubric
fn system_prompt(
    llm: &section::LlmConfig,
    input: &SettingsInputs<'_>,
    window: u64,
) -> Result<String, ClassifierError> {
    let labeled = input.tiers.labeled_tiers();
    let rubric = llm.classification_rubric.map(ClassificationRubric::from);
    if let Some(definitions) = &input.tiers.definitions {
        return Ok(custom_tier_prompt(
            definitions,
            input.classification_prompt,
            window,
            input.classification_examples,
        )?);
    }
    match llm.system_prompt.as_deref() {
        None => Ok(built_in_tier_prompt(
            input.classification_prompt,
            window,
            &labeled,
            rubric,
            input.classification_examples,
        )?),
        Some(prompt) => Ok(classification_system_prompt(
            window,
            Some(prompt),
            &labeled,
            rubric,
        )?),
    }
}
