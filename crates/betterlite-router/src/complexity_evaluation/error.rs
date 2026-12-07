use thiserror::Error;

use crate::complexity_scoring::error::ScoringError;

#[derive(Debug, Error)]
pub enum EvaluationError {
    #[error("the pinned complexity evaluation corpus is not valid: {source}")]
    Corpus {
        #[source]
        source: serde_json::Error,
    },
    #[error("the pinned auto-router preset catalog is not valid: {source}")]
    Presets {
        #[source]
        source: serde_json::Error,
    },
    #[error("the pinned complexity scorer configuration is not valid: {source}")]
    ScorerConfig {
        #[source]
        source: ScoringError,
    },
    #[error("the pinned complexity classifier failed: {source}")]
    Classification {
        #[source]
        source: ScoringError,
    },
    #[error("the pinned complexity classifier failed on case {case}: {source}")]
    Case {
        case: usize,
        #[source]
        source: ScoringError,
    },
    #[error("an empty corpus has no pass rate to report")]
    EmptyCorpus,
    #[error("the corpus is too large to compute its pass rate without overflow")]
    Overflow,
}
