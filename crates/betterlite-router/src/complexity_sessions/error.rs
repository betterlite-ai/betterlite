use thiserror::Error;

use crate::affinity_claims::error::AffinityError;
use crate::classifier_message_text::error::ClassifierTextError;
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_scoring::error::ScoringError;
use crate::complexity_turn_overrides::error::TurnOverrideError;
use crate::context_placement::error::PlacementError;

// DualCache swallows a backend failure and lets the request route; cancellation is no Exception and propagates.
#[derive(Debug, Error)]
pub enum SessionCacheError {
    #[error("the session pin cache failed: {message}")]
    Backend { message: String },
    #[error("the session pin cache read was cancelled")]
    ReadCancelled,
    #[error("the session pin cache write was cancelled")]
    WriteCancelled,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error(transparent)]
    Cache(#[from] SessionCacheError),
    #[error(transparent)]
    Affinity(#[from] AffinityError),
    #[error(transparent)]
    Text(#[from] ClassifierTextError),
    #[error(transparent)]
    Tier(#[from] TierPlacementError),
    #[error(transparent)]
    Turn(#[from] TurnOverrideError),
    #[error(transparent)]
    Placement(#[from] PlacementError),
    #[error(transparent)]
    Scoring(#[from] ScoringError),
}
