use betterlite_config::tls::TlsPolicyError;
use betterlite_core::routes::RouteMetadataError;

#[derive(Debug, thiserror::Error)]
pub enum ClassPortsError {
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Routes(#[from] RouteMetadataError),
}
