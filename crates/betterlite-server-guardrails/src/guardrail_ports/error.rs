use betterlite_auth::auth_policy_support::extract::ExtractionError;
use betterlite_core::routes::RouteMetadataError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;

#[derive(Debug, thiserror::Error)]
pub enum GuardrailPortError {
    #[error("the database guardrail could not be loaded")]
    Registry(#[from] RegistryError),
    #[error("the database guardrail is missing its id or timestamps")]
    MissingMetadata,
    #[error("the guardrail has no initialized callback")]
    MissingCallback,
    #[error("the tool route catalog is invalid")]
    Catalog(#[from] RouteMetadataError),
    #[error("the guardrail request could not be converted to tool data")]
    Request(#[from] serde_json::Error),
    #[error(transparent)]
    Extraction(#[from] ExtractionError),
}
