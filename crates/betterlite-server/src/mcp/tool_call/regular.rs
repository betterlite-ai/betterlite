use super::error::CallError;
use super::headers::{HeaderInput, prepare_headers, select_credential};
use super::retry::{Mode, execute};
use super::session::{Factory, Instructions as InstructionSource, SessionAttempt, start};
use super::tasks::{DuringTask, gather, timed};
use super::{ToolCall, ToolCalls};
use crate::mcp::upstream_auth::tokens::{extract_subject_token, obo_retry_applies};
use crate::mcp::upstream_auth::{Headers, stdio::build_stdio_env};
use crate::mcp::upstream_client::{Caller, ClientRequest, UpstreamClients};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
pub(super) async fn regular<Store, Instructions, Host>(
    calls: &ToolCalls<'_, Store, Instructions>,
    request: &ToolCall<'_, Host>,
    server: &MCPServer,
    extra: (Option<&Headers>, Option<&Headers>, Option<DuringTask>),
    context: &mut McpContext,
) -> Result<ToolCallResult, CallError>
where
    Store: Sync,
    Instructions: ServerInstructions + Sync,
    Host: ProgressHost + Sync,
{
    let credential = select_credential(
        server,
        request.server_auth_headers,
        request.mcp_auth_header.as_ref(),
    );
    let client_request = prepare_request(
        calls.clients,
        request,
        server,
        credential.as_ref(),
        (extra.0, extra.1),
    )
    .await?;
    let factory = Factory {
        clients: calls.clients,
        request: client_request,
        context,
        runtime: &calls.runtime,
        tracker: &calls.tasks,
        cancelled: &request.cancelled,
    };
    let mut attempt = start(factory, request).await?;
    finish(calls, server, &mut attempt, extra.2).await
}
async fn finish<Store, Instructions, Host>(
    calls: &ToolCalls<'_, Store, Instructions>,
    server: &MCPServer,
    attempt: &mut SessionAttempt<'_, '_, Host>,
    during: Option<DuringTask>,
) -> Result<ToolCallResult, CallError>
where
    Store: Sync,
    Instructions: ServerInstructions + Sync,
    Host: ProgressHost + Sync,
{
    let mode = if obo_retry_applies(server, attempt.factory.request.subject_token.as_ref()) {
        Mode::Obo
    } else if server.is_client_forwarded_token() {
        Mode::Forwarded(&server.fields.name)
    } else {
        Mode::Ordinary
    };
    let seconds = server
        .fields
        .timeout
        .unwrap_or(calls.clients.settings.timeout.as_secs_f64());
    let operation = async {
        let semaphore = calls.limits.semaphore(
            &server.fields.server_id,
            server.fields.max_concurrent_requests,
        )?;
        let _permit = match semaphore {
            Some(value) => Some(value.acquire_owned().await?),
            None => None,
        };
        execute(attempt, mode).await
    };
    let result = timed(seconds, gather(during, operation)).await?;
    let instructions = match &attempt.instructions {
        InstructionSource::Original(value) => value,
        InstructionSource::Current => &attempt.client.last_initialize_instructions,
    };
    calls
        .instructions
        .remember_instructions(&server.fields.server_id, instructions.as_deref());
    Ok(result)
}
async fn prepare_request<'call, Host>(
    clients: &UpstreamClients,
    request: &'call ToolCall<'_, Host>,
    server: &'call MCPServer,
    credential: Option<&'call AuthValue>,
    extra: (Option<&Headers>, Option<&Headers>),
) -> Result<ClientRequest<'call>, CallError>
where
    Host: ProgressHost + Sync,
{
    let subject = if matches!(
        server.fields.auth_type,
        Some(MCPAuth::Oauth2TokenExchange | MCPAuth::Oauth2IdJag)
    ) {
        extract_subject_token(extra.0, request.raw_headers, request.auth)?
    } else {
        None
    };
    let header_input = HeaderInput {
        server,
        credential,
        oauth: extra.0,
        raw: request.raw_headers,
        auth: request.auth,
    };
    let headers = request_headers(clients, &header_input, extra.1).await?;
    Ok(ClientRequest {
        server,
        mcp_auth_header: credential,
        extra_headers: headers,
        stdio_env: build_stdio_env(server, request.raw_headers),
        subject_token: subject,
        caller: Caller {
            auth: request.auth,
            raw_headers: request.raw_headers,
            client_ip: request.client_ip,
            root_path: request.root_path,
        },
        protocol_override: None,
    })
}
async fn request_headers(
    clients: &UpstreamClients,
    input: &HeaderInput<'_>,
    hook: Option<&Headers>,
) -> Result<Headers, CallError> {
    let static_headers = clients
        .environment
        .static_headers(input.server, input.auth, true)
        .await?;
    Ok(prepare_headers(input, static_headers.as_ref(), hook)?)
}
