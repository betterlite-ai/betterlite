use thiserror::Error;

use crate::adaptive_classification::error::AdaptiveClassificationError;
use crate::adaptive_selection::error::AdaptiveSelectionError;
use crate::capability_classifier::error::CapabilityError;
use crate::capability_classifier::validation::ValidationError;
use crate::capability_forecast::error::ForecastError;
use crate::complexity_adaptive_placement::error::AdaptivePlacementError;
use crate::complexity_config::error::ComplexityConfigError;
use crate::complexity_scoring::error::ScoringError;
use crate::jev_classifier::settings::SettingsError as JevSettingsError;
use crate::llm_classifier::error::ClassifierError;
use crate::quality_router::error::QualityRouterError;
use crate::semantic_router::index::RouteIndexError;
use crate::tier_artifact_predictor::error::PredictorError;
use crate::tier_definitions::checks::ClassifierKind;
use crate::two_solver_classifier::error::TwoSolverError;
use crate::two_solver_classifier::settings::SettingsError as SolverSettingsError;

#[derive(Debug, Error)]
pub enum RegistrationError {
    #[error(
        "{label} deployment {model_name} with tags {tags:?} already exists; use a different model name or different tags"
    )]
    Duplicate {
        label: &'static str,
        model_name: String,
        tags: Vec<String>,
    },
    #[error(
        "auto_router_config_path or auto_router_config is required for auto-router deployments"
    )]
    MissingRouteConfig,
    #[error("auto_router_default_model is required for auto-router deployments")]
    MissingRouteDefault,
    #[error("auto_router_embedding_model is required for auto-router deployments")]
    MissingEmbeddingModel,
    #[error(
        "complexity_router_default_model is required for complexity-router deployments, or configure tiers in complexity_router_config"
    )]
    MissingComplexityDefault,
    #[error("classifier_fallback='default_model' requires a default model")]
    FallbackWithoutDefault,
    #[error("classifier_llm_config is required when classifier_type is {}", .kind.name())]
    MissingClassifierModel { kind: ClassifierKind },
    #[error("classifier_type {} has no completion to call", .kind.name())]
    ClassifierUnavailable { kind: ClassifierKind },
    #[error(
        "quality_router_default_model is required for quality-router deployments, or set default_model in quality_router_config"
    )]
    MissingQualityDefault,
    #[error("adaptive_router_config is required for adaptive-router deployments")]
    MissingAdaptiveConfig,
    #[error(transparent)]
    RouteIndex(#[from] RouteIndexError),
    #[error(transparent)]
    ComplexityConfig(#[from] ComplexityConfigError),
    #[error(transparent)]
    Scoring(#[from] ScoringError),
    #[error(transparent)]
    Predictor(#[from] PredictorError),
    #[error(transparent)]
    Placement(#[from] AdaptivePlacementError),
    #[error(transparent)]
    Classifier(#[from] ClassifierError),
    #[error(transparent)]
    TwoSolver(#[from] TwoSolverError),
    #[error(transparent)]
    SolverSettings(#[from] SolverSettingsError),
    #[error(transparent)]
    JevSettings(#[from] JevSettingsError),
    // a gateway part the classifier needs could not be read, such as a secret or the response log
    #[error("classifier_type {} cannot be built: {message}", .kind.name())]
    Gateway {
        kind: ClassifierKind,
        message: String,
    },
    #[error(transparent)]
    Capability(#[from] CapabilityError),
    #[error(transparent)]
    CapabilityConfig(#[from] ValidationError),
    #[error(transparent)]
    Forecast(#[from] ForecastError),
    #[error(transparent)]
    Quality(#[from] QualityRouterError),
    #[error(transparent)]
    AdaptiveConfig(#[from] AdaptiveClassificationError),
    #[error(transparent)]
    Adaptive(#[from] AdaptiveSelectionError),
    #[error("the tier pools do not serialize: {source}")]
    Wire {
        #[from]
        source: serde_json::Error,
    },
}
