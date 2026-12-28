use betterlite_redact::error::RedactionError;
use thiserror::Error;

use crate::proxy_logging::state::ProxyLoggingError;

#[derive(Debug, Error)]
pub enum ParallelLimiterError {
    #[error(
        "the routing counter cache is unavailable, so the parallel request limiter cannot read deployment health"
    )]
    RoutingCounters,
    #[error(transparent)]
    Redactor(#[from] RedactionError),
    #[error(transparent)]
    Install(#[from] ProxyLoggingError),
}
