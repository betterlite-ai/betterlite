use thiserror::Error;

use crate::app::inference::attempt_logging::own_call::error::OwnCallError;
use crate::app::inference::own_call_logging::OwnCallLoggingError;
use crate::app::inference::router_calls::error::RouterCallsError;

#[derive(Debug, Error)]
pub(crate) enum ClassifierRouterError {
    #[error("the server state the classifier router calls through is gone")]
    StateGone,
    #[error(transparent)]
    Calls(RouterCallsError),
    #[error(transparent)]
    Logging(OwnCallLoggingError),
    #[error(transparent)]
    Setup(OwnCallError),
}
