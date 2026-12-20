use serde::{Deserialize, Serialize};

use crate::fuse_presets::{PresetKind, ProfileText, resolve_fuse_profile};

use super::error::TwoSolverError;

// LLMV2Config's declaration defaults
pub const DEFAULT_EFFICIENT_TIER: &str = "SIMPLE";
pub const DEFAULT_CAPABLE_TIER: &str = "REASONING";
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 1024;
pub const PROMPT_VERSION: &str = "llm-v2-1";
pub const MAX_CALIBRATION_VERSION_LEN: usize = 512;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    JsonSchema,
    JsonObject,
}

// LLMV2Calibration.prompt_version: the only prompt version this config knows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptVersion {
    #[serde(rename = "llm-v2-1")]
    LlmV2One,
}

impl PromptVersion {
    pub fn parse(text: &str) -> Result<Self, TwoSolverError> {
        if text == PROMPT_VERSION {
            return Ok(Self::LlmV2One);
        }
        Err(TwoSolverError::PromptVersion {
            value: text.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbabilityCalibration {
    pub slope: f64,
    pub intercept: f64,
}

impl ProbabilityCalibration {
    fn validate(self) -> Result<Self, TwoSolverError> {
        if !self.slope.is_finite() || self.slope <= 0.0_f64 {
            return Err(TwoSolverError::CalibrationSlope { value: self.slope });
        }
        let intercept_ok = self.intercept.is_finite();
        if !intercept_ok {
            return Err(TwoSolverError::CalibrationIntercept {
                value: self.intercept,
            });
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub version: String,
    pub prompt_version: PromptVersion,
    pub efficient: ProbabilityCalibration,
    pub capable: ProbabilityCalibration,
}

impl Calibration {
    fn validate(mut self) -> Result<Self, TwoSolverError> {
        let trimmed = self.version.trim();
        let characters = trimmed.chars().count();
        if characters == 0 || characters > MAX_CALIBRATION_VERSION_LEN {
            return Err(TwoSolverError::CalibrationVersion { characters });
        }
        self.version = trimmed.to_owned();
        self.efficient = self.efficient.validate()?;
        self.capable = self.capable.validate()?;
        Ok(self)
    }
}

// LLMV2Config after env resolution: the tier names stay as configured, as the pinned model keeps them
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub efficient_tier: String,
    pub capable_tier: String,
    pub efficient_profile: Option<ProfileText>,
    pub capable_profile: Option<ProfileText>,
    pub harness: Option<ProfileText>,
    pub efficient_profile_preset: Option<String>,
    pub capable_profile_preset: Option<String>,
    pub harness_preset: Option<String>,
    pub max_quality_gap: f64,
    pub max_output_tokens: u32,
    pub response_format: ResponseFormat,
    pub calibration: Option<Calibration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTexts {
    pub efficient: ProfileText,
    pub capable: ProfileText,
    pub harness: ProfileText,
}

impl Config {
    pub fn validate(mut self) -> Result<Self, TwoSolverError> {
        self.profile_texts()?;
        let gap_in_range =
            self.max_quality_gap.is_finite() && (0.0_f64..=1.0_f64).contains(&self.max_quality_gap);
        if !gap_in_range {
            return Err(TwoSolverError::QualityGap {
                value: self.max_quality_gap,
            });
        }
        if self.max_output_tokens == 0 {
            return Err(TwoSolverError::MaxOutputTokens);
        }
        self.calibration = self
            .calibration
            .take()
            .map(Calibration::validate)
            .transpose()?;
        Ok(self)
    }

    // LLMV2Config._profile_texts: each profile resolves through B10087's catalog exactly once
    pub fn profile_texts(&self) -> Result<ProfileTexts, TwoSolverError> {
        let efficient = resolve_fuse_profile(
            self.efficient_profile.as_ref(),
            self.efficient_profile_preset.as_deref(),
            PresetKind::Model,
        )?
        .ok_or(TwoSolverError::EfficientProfileUnresolved)?;
        let capable = resolve_fuse_profile(
            self.capable_profile.as_ref(),
            self.capable_profile_preset.as_deref(),
            PresetKind::Model,
        )?
        .ok_or(TwoSolverError::CapableProfileUnresolved)?;
        let harness = resolve_fuse_profile(
            self.harness.as_ref(),
            self.harness_preset.as_deref(),
            PresetKind::Harness,
        )?
        .ok_or(TwoSolverError::HarnessUnresolved)?;
        Ok(ProfileTexts {
            efficient,
            capable,
            harness,
        })
    }
}
