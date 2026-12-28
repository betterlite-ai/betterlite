use betterlite_auth::auth_policy_support::extract::ExtractionError;
use betterlite_core::routes::RouteMetadataError;

#[derive(Debug, thiserror::Error)]
pub enum GuardrailPortError {
    #[error("the tool route catalog is invalid")]
    Catalog(#[from] RouteMetadataError),
    #[error("the guardrail request could not be converted to tool data")]
    Request(#[from] serde_json::Error),
    #[error(transparent)]
    Extraction(#[from] ExtractionError),
}
