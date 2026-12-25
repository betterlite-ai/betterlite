use super::error::CallError;
use crate::mcp::upstream_auth::failures::{AuthChallenge, upstream_auth_failure};
use async_trait::async_trait;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::stream::StreamFailure;
use betterlite_mcp::client::tools::calling::error_tool_result;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::faults::list_outcomes::{ListFailure, ListFailureKind, UpstreamResponseView};
use rmcp::ServiceError;
use std::error::Error as StdError;
use std::sync::Arc;
#[async_trait]
pub(super) trait Attempt {
    async fn call(&mut self, raise: bool) -> Result<ToolCallResult, SessionError<SdkError>>;
    async fn refresh(&mut self) -> Result<(), CallError>;
}
pub(super) enum Mode<'call> {
    Ordinary,
    Forwarded(&'call str),
    Obo,
}
pub(super) async fn execute<Call>(
    call: &mut Call,
    mode: Mode<'_>,
) -> Result<ToolCallResult, CallError>
where
    Call: Attempt,
{
    let failure = match call.call(!matches!(mode, Mode::Ordinary)).await {
        Ok(result) => return Ok(result),
        Err(error @ (SessionError::Cancelled | SessionError::CleanupTimedOut)) => {
            return Err(CallError::Session(error));
        }
        Err(error) => error,
    };
    let challenge = auth_failure(&failure);
    match mode {
        Mode::Obo if challenge.is_some() => {
            call.refresh().await?;
            Ok(call.call(false).await?)
        }
        Mode::Forwarded(server) => {
            if let Some(AuthChallenge {
                status: 401,
                www_authenticate,
            }) = challenge
            {
                return Err(CallError::UpstreamAuth {
                    status: 401,
                    www_authenticate,
                    server: server.to_owned(),
                });
            }
            tracing::warn!(
                "Pass-through MCP tool call failed against {server} (non-auth, SessionError)"
            );
            Ok(error_tool_result(&failure))
        }
        Mode::Obo => Ok(error_tool_result(&failure)),
        Mode::Ordinary => Err(CallError::Session(failure)),
    }
}
fn auth_failure(error: &(dyn StdError + 'static)) -> Option<AuthChallenge> {
    let mut current = Some(error);
    while let Some(cause) = current {
        if let Some(McpHttpError::Status(head)) = cause.downcast_ref::<McpHttpError>() {
            let response = UpstreamResponseView {
                status: head.status,
                www_authenticate: head
                    .headers
                    .get("www-authenticate")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
            };
            return upstream_auth_failure(&ListFailure {
                kind: ListFailureKind::Other,
                responses: vec![response],
            });
        }
        if let Some(SdkError::Http(http)) = cause.downcast_ref::<SdkError>() {
            return auth_failure(http.as_ref());
        }
        if let Some(SdkError::Service(ServiceError::TransportSend(send))) =
            cause.downcast_ref::<SdkError>()
        {
            return auth_failure(send.error.as_ref());
        }
        if let Some(source) = cause.downcast_ref::<Arc<SdkError>>() {
            return auth_failure(source.as_ref());
        }
        if let Some(stream) = cause.downcast_ref::<Arc<StreamFailure<SdkError>>>() {
            return auth_failure(stream.source_error().as_ref());
        }
        current = cause.source();
    }
    None
}
