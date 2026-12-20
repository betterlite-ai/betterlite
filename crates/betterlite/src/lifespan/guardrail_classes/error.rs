use betterlite_config::tls::TlsPolicyError;
use betterlite_core::routes::RouteMetadataError;
use betterlite_redact::error::RedactionError;

#[derive(Debug, thiserror::Error)]
pub enum ClassPortsError {
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Routes(#[from] RouteMetadataError),
    #[error("the tool permission cache redactor could not be built")]
    ToolCache(#[from] RedactionError),
}
