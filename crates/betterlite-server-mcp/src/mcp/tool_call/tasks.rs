use super::error::CallError;
use crate::mcp::upstream_client::ClientError;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use std::{future::Future, time::Duration};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
pub(super) type DuringTask = AbortOnDropHandle<Result<(), ProxyHookError>>;
pub(super) async fn gather<Call>(
    hook: Option<DuringTask>,
    call: Call,
) -> Result<ToolCallResult, CallError>
where
    Call: Future<Output = Result<ToolCallResult, CallError>>,
{
    let during = async {
        if let Some(task) = hook {
            task.await??;
        }
        Ok::<(), CallError>(())
    };
    let outcome = tokio::try_join!(biased; during, call);
    if let Err(error) = &outcome
        && matches!(
            error,
            CallError::Hook(ProxyHookError::Http { .. } | ProxyHookError::GuardrailRaised { .. })
                | CallError::Client(ClientError::Credential { .. } | ClientError::Forbidden(_))
                | CallError::Forbidden(_)
        )
    {
        tracing::error!("Guardrail blocked MCP tool call during result check: {error}");
    }
    outcome.map(|((), result)| result)
}
pub(super) async fn timed<Call>(seconds: f64, call: Call) -> Result<ToolCallResult, CallError>
where
    Call: Future<Output = Result<ToolCallResult, CallError>>,
{
    if seconds <= 0.0_f64 {
        return Err(CallError::Timeout { seconds });
    }
    let duration = Duration::try_from_secs_f64(seconds)?;
    timeout(duration, call)
        .await
        .map_err(|_elapsed| CallError::Timeout { seconds })?
}
