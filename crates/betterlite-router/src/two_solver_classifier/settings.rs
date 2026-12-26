use std::time::Duration;

use betterlite_models::decisions::Json;
use thiserror::Error;

use crate::classifier_context::images::{ClassifierGate, VisionSettings};
use crate::classifier_context::settings::ContextSettings;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};
use crate::llm_classifier::settings::SettingsInputs;
use crate::tier_definitions::model::TierSet;

use super::config::Config;
use super::error::TwoSolverError;
use super::prompt::{response_format, system_prompt};

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("classifier_llm_config is not set")]
    MissingClassifierConfig,
    #[error(transparent)]
    Solver(#[from] TwoSolverError),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SolverSettings {
    pub config: Config,
    pub efficient_tier: Tier,
    pub capable_tier: Tier,
    pub model: String,
    pub system_prompt: String,
    pub response_format: Json,
    pub reasoning_effort: Option<String>,
    pub timeout: Duration,
    pub circuit_cooldown_seconds: Option<f64>,
    pub context: ContextSettings,
    pub vision: VisionSettings,
    pub gate: ClassifierGate,
    pub turn_off_message_logging: bool,
}

impl SolverSettings {
    pub fn resolve(
        input: &SettingsInputs<'_>,
        config: &Config,
        turn_off_message_logging: bool,
    ) -> Result<Self, SettingsError> {
        let llm = input
            .classifier
            .classifier_llm_config
            .as_ref()
            .ok_or(SettingsError::MissingClassifierConfig)?;
        let (efficient_tier, efficient) =
            first_model(input.tiers, "efficient_tier", &config.efficient_tier)?;
        let (capable_tier, capable) =
            first_model(input.tiers, "capable_tier", &config.capable_tier)?;
        let format = serde_json::to_value(response_format(config.response_format)?)
            .map_err(TwoSolverError::from)?;
        Ok(Self {
            config: config.clone(),
            efficient_tier,
            capable_tier,
            model: llm.model.clone(),
            system_prompt: system_prompt(config, efficient, capable)?,
            response_format: serde_json::from_value(format).map_err(TwoSolverError::from)?,
            reasoning_effort: llm.reasoning_effort.map(|effort| effort.name().to_owned()),
            timeout: Duration::from_millis(u64::try_from(llm.timeout_ms).unwrap_or(0)),
            circuit_cooldown_seconds: llm.circuit_breaker_enabled.then_some(llm.cooldown_seconds),
            context: input.context,
            vision: VisionSettings {
                enabled: llm.vision.enabled,
                max_images: llm.vision.max_images,
                model_declares_vision_support: input.model_declares_vision_support,
            },
            gate: ClassifierGate::CallsLlm,
            turn_off_message_logging,
        })
    }
}

fn first_model<'tiers>(
    tiers: &'tiers TierSet,
    field: &'static str,
    name: &str,
) -> Result<(Tier, &'tiers str), TwoSolverError> {
    let tier = ComplexityTier::built_in(name).ok_or_else(|| TwoSolverError::UnknownTier {
        field,
        tier: name.to_owned(),
    })?;
    let entry = tiers
        .pools
        .get(name)
        .and_then(|pool| pool.models().first())
        .ok_or_else(|| TwoSolverError::TierModelGroup {
            tier: name.to_owned(),
        })?;
    Ok((Tier::BuiltIn(tier), entry.model_name.as_str()))
}
