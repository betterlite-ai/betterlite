use std::time::TryFromFloatSecsError;

use betterlite_bedrock_guardrails::bedrock_transport::BedrockGuardrailError;

use crate::lakera::error::LakeraBaseError;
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
    LakeraBase(#[from] LakeraBaseError),
    #[error(transparent)]
    LakeraV2(#[from] LakeraV2Error),
}
