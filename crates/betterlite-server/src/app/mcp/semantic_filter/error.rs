use std::sync::Arc;

use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::mcp::upstream::UpstreamBuildError;

// why the gateway runtime could not be built; every build the lifespan asked for then fails with this text
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(transparent)]
    Calls(#[from] RouterCallsError),
    #[error(transparent)]
    Upstream(#[from] Arc<UpstreamBuildError>),
}
