use std::time::Duration;

use betterlite_config::sections::llm_classifier as llm_section;
use betterlite_models::decisions::Json;

use crate::capability_forecast::config::{Config, ResponseFormat};
use crate::capability_forecast::prompt::{response_format, system_prompt};
use crate::classifier_context::images::VisionSettings;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};

use super::error::CapabilityError;

// everything one capability router needs, resolved once from its config and its classifier settings
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub capability: Config,
    pub llm: LlmSettings,
    pub efficient_tier: Tier,
    pub capable_tier: Tier,
    pub circuit_cooldown_seconds: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlmSettings {
    pub model: String,
    pub system_prompt: String,
    // the packaged response format wrapper, kept as the payload carries it
    pub response_format: Json,
    pub reasoning_effort: Option<String>,
    pub timeout: Duration,
    pub vision: VisionSettings,
}

pub struct SettingsInputs<'input> {
    pub classifier: &'input llm_section::Config,
    pub capability: &'input Config,
    pub model_declares_vision_support: bool,
}

impl Settings {
    pub fn resolve(input: &SettingsInputs<'_>) -> Result<Self, CapabilityError> {
        let Some(llm) = input.classifier.classifier_llm_config.as_ref() else {
            return Err(CapabilityError::MissingClassifierConfig);
        };
        let mode = input.capability.response_format;
        Ok(Self {
            capability: input.capability.clone(),
            llm: LlmSettings {
                model: llm.model.clone(),
                system_prompt: system_prompt(mode)?,
                response_format: serde_json::from_value(serde_json::to_value(response_format(
                    mode,
                ))?)?,
                reasoning_effort: llm.reasoning_effort.map(|effort| effort.name().to_owned()),
                timeout: Duration::from_millis(u64::try_from(llm.timeout_ms).unwrap_or(0)),
                vision: VisionSettings {
                    enabled: llm.vision.enabled,
                    max_images: llm.vision.max_images,
                    model_declares_vision_support: input.model_declares_vision_support,
                },
            },
            efficient_tier: built_in_tier(&input.capability.efficient_tier)?,
            capable_tier: built_in_tier(&input.capability.capable_tier)?,
            circuit_cooldown_seconds: llm.circuit_breaker_enabled.then_some(llm.cooldown_seconds),
        })
    }
}

// capability_classifier_config rejects tier_definitions, so its two tiers always name the built-in ladder
fn built_in_tier(name: &str) -> Result<Tier, CapabilityError> {
    ComplexityTier::built_in(name)
        .map(Tier::BuiltIn)
        .ok_or_else(|| CapabilityError::UnknownTier {
            tier: name.to_owned(),
        })
}
