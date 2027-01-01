use thiserror::Error;

use crate::app::inference::own_call_logging::OwnCallLoggingError;
use crate::app::inference::router_calls::error::RouterCallsError;

#[derive(Debug, Error)]
pub enum ClassifierRouterError {
    #[error("the server state the classifier router calls through is gone")]
    StateGone,
    #[error(transparent)]
    Calls(RouterCallsError),
    #[error(transparent)]
    Logging(OwnCallLoggingError),
}
