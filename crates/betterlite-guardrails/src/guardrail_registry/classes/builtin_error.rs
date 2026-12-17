use std::time::TryFromFloatSecsError;

use betterlite_bedrock_guardrails::bedrock_transport::BedrockGuardrailError;
use betterlite_config::loader::ConfigError;

use crate::lakera_v2::error::LakeraV2Error;

#[derive(Debug, thiserror::Error)]
pub enum BuiltinBuildError {
    #[error(transparent)]
    Bedrock(#[from] BedrockGuardrailError),
    #[error("the Bedrock guardrail timeout {seconds} is not a valid duration")]
    BedrockTimeout {
        seconds: f64,
        #[source]
        source: TryFromFloatSecsError,
    },
    #[error(transparent)]
    LakeraV2(#[from] LakeraV2Error),
    #[error(transparent)]
    ScanCache(#[from] ConfigError),
}

impl BuiltinBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Bedrock(_)
            | Self::BedrockTimeout { .. }
            | Self::LakeraV2(_)
            | Self::ScanCache(_) => true,
        }
    }
}
