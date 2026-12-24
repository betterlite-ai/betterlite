use betterlite_config::tls::TlsPolicyError;
use betterlite_core::routes::RouteMetadataError;
use betterlite_guardrails::primitives::error::PrimitiveError;

#[derive(Debug, thiserror::Error)]
pub enum ClassPortsError {
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Routes(#[from] RouteMetadataError),
    #[error(transparent)]
    Primitives(#[from] PrimitiveError),
}
