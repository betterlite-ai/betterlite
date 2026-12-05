use super::error::OperationsError;
use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_mcp::faults::list_outcomes::{
    ListFaultCategory, ServerListFault, ServerListOk, ServerOutcome,
};
use futures_util::FutureExt as _;
use std::error::Error as StdError;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use tokio::time::timeout;

pub(super) async fn guarded<Pending, Policy>(
    pending: Pending,
    limit: Duration,
) -> (Vec<MCPTool>, ServerOutcome)
where
    Pending: Future<Output = Result<Vec<MCPTool>, OperationsError<Policy>>>,
    Policy: StdError + 'static,
{
    let tag = match timeout(limit, AssertUnwindSafe(pending).catch_unwind()).await {
        Ok(Ok(Ok(tools))) => {
            let outcome = ServerOutcome::Ok(ServerListOk {
                tool_count: tools.len(),
            });
            return (tools, outcome);
        }
        Ok(Ok(Err(error))) => return (Vec::new(), ServerOutcome::Fault(error.fault())),
        Ok(Err(_panic)) => ListFaultCategory::Internal,
        Err(_elapsed) => ListFaultCategory::Timeout,
    };
    (
        Vec::new(),
        ServerOutcome::Fault(ServerListFault {
            tag,
            status_code: None,
        }),
    )
}
