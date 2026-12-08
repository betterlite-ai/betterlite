use super::ToolCall;
use super::error::CallError;
use super::retry::Attempt;
use crate::mcp::upstream_client::resolution::subject;
use crate::mcp::upstream_client::{ClientRequest, UpstreamClients};
use async_trait::async_trait;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::client::SessionClient;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::tools::calling::{CallToolOptions, call_tool};
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::tools::tool_calls::CallRequest;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use std::sync::Arc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
pub(super) struct Factory<'factory, 'call> {
    pub(super) clients: &'factory UpstreamClients,
    pub(super) request: ClientRequest<'call>,
    pub(super) context: &'factory mut McpContext,
    pub(super) runtime: &'factory Arc<SdkRuntime>,
    pub(super) tracker: &'factory TaskTracker,
    pub(super) cancelled: &'factory CancellationToken,
}
impl Factory<'_, '_> {
    pub(super) async fn create(&mut self) -> Result<SessionClient<SdkRuntime>, CallError> {
        let prepared = self
            .clients
            .create_client(&mut self.request, self.context)
            .await?;
        Ok(SessionClient {
            runtime: Arc::clone(self.runtime),
            auth: prepared.auth,
            settings: prepared.settings,
            tracker: self.tracker.clone(),
            caller_cancelled: self.cancelled.clone(),
            last_initialize_instructions: None,
        })
    }
}
pub(super) enum Instructions {
    Current,
    Original(Option<String>),
}
pub(super) struct SessionAttempt<'attempt, 'call, Host: ProgressHost> {
    pub(super) factory: Factory<'attempt, 'call>,
    pub(super) client: SessionClient<SdkRuntime>,
    pub(super) instructions: Instructions,
    pub(super) params: CallRequest,
    pub(super) progress: Option<&'attempt Host>,
    pub(super) allow_input: bool,
}
#[async_trait]
impl<Host: ProgressHost + Sync> Attempt for SessionAttempt<'_, '_, Host> {
    async fn call(&mut self, raise: bool) -> Result<ToolCallResult, SessionError<SdkError>> {
        call_tool(
            &mut self.client,
            &self.params,
            self.progress,
            CallToolOptions {
                raise_on_error: raise,
                allow_input_required: self.allow_input,
            },
        )
        .await
    }
    async fn refresh(&mut self) -> Result<(), CallError> {
        let input = &self.factory.request;
        if let Some(spec) = to_server_spec(input.server)? {
            let principal = subject(&input.caller, input.subject_token.as_ref())?;
            self.factory
                .clients
                .services
                .credentials
                .invalidate_credentials(&principal, &spec)
                .await;
        }
        self.instructions =
            Instructions::Original(self.client.last_initialize_instructions.clone());
        self.client = self.factory.create().await?;
        Ok(())
    }
}
pub(super) async fn start<'attempt, 'call, Host>(
    mut factory: Factory<'attempt, 'call>,
    request: &'attempt ToolCall<'_, Host>,
) -> Result<SessionAttempt<'attempt, 'call, Host>, CallError>
where
    Host: ProgressHost + Sync,
{
    let client = factory.create().await?;
    let params = CallRequest {
        name: request.name.to_owned(),
        arguments: Some(serde_json::from_slice(&serde_json::to_vec(
            &request.arguments,
        )?)?),
    };
    Ok(SessionAttempt {
        factory,
        client,
        instructions: Instructions::Current,
        params,
        progress: request.progress,
        allow_input: request.wire_compat == WireCompat::Modern,
    })
}
