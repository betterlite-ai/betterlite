use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_cache::backend::BackendError;

pub mod auth_cache;
pub mod cache;
pub mod clock;
pub mod harness;
pub mod journal;
pub mod transports;

#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error(transparent)]
    Instant(#[from] chrono::ParseError),
    #[error(transparent)]
    Fields(#[from] serde_json::Error),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Cache(#[from] BackendError),
}
