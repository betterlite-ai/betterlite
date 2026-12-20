use thiserror::Error;

use crate::classifier_message_text::error::ClassifierTextError;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_scoring::error::ScoringError;
use crate::complexity_turn_overrides::error::TurnOverrideError;

#[derive(Debug, Error)]
pub enum PickError {
    #[error(transparent)]
    Placement(#[from] TierPlacementError),
    // the plugin path's "No candidate models left for tier ... after routing-plugin filtering" ValueError
    #[error("no candidate models left for tier {tier} after routing-plugin filtering")]
    Refused { tier: String },
}

#[derive(Debug, Error)]
pub enum GateError {
    #[error(transparent)]
    Pick(#[from] PickError),
    #[error(transparent)]
    Scoring(#[from] ScoringError),
    #[error(transparent)]
    PlanMode(#[from] ClassifierTextError),
    #[error(transparent)]
    Tier(#[from] TurnOverrideError),
    #[error("a gate value is not representable as JSON: {source}")]
    Json {
        #[from]
        source: serde_json::Error,
    },
    #[error(
        "Auto-router {model} received a request with image input, but no model at or above the decided tier accepts images and modality_routing is enabled. Tiers checked: {tiers}. Add a vision-capable model to a tier, or set a vision-capable default_model, or remove the image content."
    )]
    NoVisionCandidate { model: String, tiers: String },
    #[error("the routing decision carries an unknown cause: {cause}")]
    UnknownCause { cause: String },
}

impl GateError {
    // BadRequestError's status for the one error the hook raises itself; every other gate fault is a server error
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::NoVisionCandidate { .. } => 400_u16,
            Self::Pick(_)
            | Self::Scoring(_)
            | Self::PlanMode(_)
            | Self::Tier(_)
            | Self::Json { .. }
            | Self::UnknownCause { .. } => 500_u16,
        }
    }

    // the exception class name a proxy body reports for this fault
    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::NoVisionCandidate { .. } => "BadRequestError",
            Self::Pick(_)
            | Self::Scoring(_)
            | Self::PlanMode(_)
            | Self::Tier(_)
            | Self::Json { .. }
            | Self::UnknownCause { .. } => "InternalServerError",
        }
    }
}
