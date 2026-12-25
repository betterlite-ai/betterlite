use std::str::Utf8Error;

use thiserror::Error;

use crate::fuse_presets::error::FusePresetsError;

#[derive(Debug, Error)]
pub enum TwoSolverError {
    #[error(transparent)]
    FusePresets(#[from] FusePresetsError),
    #[error("efficient_profile requires text or a known efficient_profile_preset")]
    EfficientProfileUnresolved,
    #[error("capable_profile requires text or a known capable_profile_preset")]
    CapableProfileUnresolved,
    #[error("harness requires text or a known harness_preset")]
    HarnessUnresolved,
    #[error("max_quality_gap must be a finite number between 0 and 1, got {value}")]
    QualityGap { value: f64 },
    #[error("max_output_tokens must be at least 1")]
    MaxOutputTokens,
    #[error("calibration.version must be 1 to 512 characters after trimming, found {characters}")]
    CalibrationVersion { characters: usize },
    #[error("calibration.prompt_version must be llm-v2-1, got {value:?}")]
    PromptVersion { value: String },
    #[error("calibration.slope must be a finite number greater than 0, got {value}")]
    CalibrationSlope { value: f64 },
    #[error("calibration.intercept must be a finite number, got {value}")]
    CalibrationIntercept { value: f64 },
    #[error("the classifier reply is {bytes} bytes, over the {limit}-byte parsing limit")]
    ReplyTooLarge { bytes: usize, limit: usize },
    #[error("the classifier reply is not valid UTF-8")]
    ReplyNotText {
        #[source]
        source: Utf8Error,
    },
    #[error("the classifier reply contains no complete JSON object")]
    NoVerdictObject,
    #[error("the classifier verdict does not match its schema: {source}")]
    VerdictSchema {
        #[source]
        source: serde_json::Error,
    },
    #[error("the verdict crux must contain non-whitespace text")]
    BlankCrux,
    #[error("the {forecast} forecast likely_failure must contain non-whitespace text")]
    BlankFailure { forecast: &'static str },
    #[error("the {forecast} forecast p_solve must be a finite number between 0 and 1, got {value}")]
    SolveProbability { forecast: &'static str, value: f64 },
    #[error("a JSON value could not be rendered")]
    Serialization {
        #[from]
        source: serde_json::Error,
    },
    #[error("llm_v2_config requires classifier_type llm_v2")]
    ConfigWithoutType,
    #[error("llm_v2_config is required when classifier_type is llm_v2")]
    ConfigRequired,
    #[error("llm_v2 always fails closed to capable_tier; classifier_fallback cannot override it")]
    FallbackOverride,
    #[error("llm_v2 requires two built-in tiers and adaptive=false")]
    BuiltInTiersOnly,
    #[error("llm_v2 uses its packaged prompt; complexity prompt overrides are not supported")]
    PromptOverride,
    #[error("llm_v2 {field} {tier:?} does not name a built-in tier")]
    UnknownTier { field: &'static str, tier: String },
    #[error("llm_v2 efficient_tier must precede capable_tier")]
    TierOrder,
    #[error("llm_v2 requires exactly its efficient and capable tiers")]
    TierSetMismatch,
    #[error("llm_v2 requires one model in the {tier} tier")]
    TierModelGroup { tier: String },
    #[error("llm_v2 requires one distinct model group in each tier, both name {model:?}")]
    SameTierModel { model: String },
}
