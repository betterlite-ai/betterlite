use std::time::TryFromFloatSecsError;

use betterlite_config::loader::ConfigError;
use thiserror::Error;

use crate::akto::error::AktoError;
use crate::block_code_execution::initializer::InitializerError;
use crate::crowdstrike_aidr::error::CrowdStrikeError;
use crate::generic_guardrail_api::contract::GenericApiBuildError;
use crate::grayswan::construction::GraySwanGuardrailSetupError;
use crate::hiddenlayer::evaluation::error::EvaluationError;
use crate::hiddenlayer::hiddenlayer_authentication::error::HiddenlayerError;
use crate::hiddenlayer::hiddenlayer_authentication::token::JwtError;
use crate::promptguard::error::PromptGuardError;
use crate::qohash::QostodianNexusError;
use crate::qualifire::error::QualifireError;
use crate::singulr::settings::SettingsError;
use crate::zscaler_ai_guard::error::ZscalerAiGuardError;

// one wrapper variant per error a held apply-only vendor constructor can return
#[derive(Debug, Error)]
pub enum ApplyVendorError {
    #[error(transparent)]
    Akto(#[from] AktoError),
    #[error(transparent)]
    BlockCodeExecution(#[from] InitializerError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    CrowdStrike(#[from] CrowdStrikeError),
    #[error(transparent)]
    DeepKeepSecrets(ConfigError),
    #[error(transparent)]
    GenericApi(#[from] GenericApiBuildError),
    #[error(transparent)]
    GraySwan(#[from] GraySwanGuardrailSetupError),
    #[error(transparent)]
    Hiddenlayer(#[from] EvaluationError),
    #[error(transparent)]
    PromptGuard(#[from] PromptGuardError),
    #[error(transparent)]
    QostodianNexus(#[from] QostodianNexusError),
    #[error(transparent)]
    Qualifire(#[from] QualifireError),
    #[error(transparent)]
    Singulr(#[from] SettingsError),
    #[error(transparent)]
    Zscaler(#[from] ZscalerAiGuardError),
    #[error("{path} must be a nonnegative number of seconds")]
    NegativeTimeout { path: String },
    #[error("{path} must be a finite nonnegative number of seconds")]
    InvalidTimeout {
        path: String,
        #[source]
        source: TryFromFloatSecsError,
    },
}

impl ApplyVendorError {
    // LiteLLM skips a guardrail whose constructor raises ValueError or TypeError; these raise a plain Exception or RuntimeError
    // JwtError::Decode skips: _get_jwt's resp.json() raises requests' JSONDecodeError, a ValueError (hiddenlayer.py L205)
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::CrowdStrike(CrowdStrikeError::MissingEnvironment { .. })
            | Self::DeepKeepSecrets(_)
            | Self::GraySwan(GraySwanGuardrailSetupError::MissingSecrets(_))
            | Self::Hiddenlayer(EvaluationError::Auth(
                HiddenlayerError::MissingApiId
                | HiddenlayerError::MissingApiKey
                | HiddenlayerError::Jwt(
                    JwtError::Transport { .. }
                    | JwtError::Status { .. }
                    | JwtError::InvalidResponse { .. }
                    | JwtError::Body { .. }
                    | JwtError::TooLarge { .. },
                ),
            ))
            | Self::PromptGuard(PromptGuardError::MissingCredentials) => false,
            Self::Akto(_)
            | Self::BlockCodeExecution(_)
            | Self::Config(_)
            | Self::CrowdStrike(_)
            | Self::GenericApi(_)
            | Self::GraySwan(_)
            | Self::Hiddenlayer(_)
            | Self::PromptGuard(_)
            | Self::QostodianNexus(_)
            | Self::Qualifire(_)
            | Self::Singulr(_)
            | Self::Zscaler(_)
            | Self::NegativeTimeout { .. }
            | Self::InvalidTimeout { .. } => true,
        }
    }
}
