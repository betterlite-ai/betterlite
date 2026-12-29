use std::sync::{Arc, Weak};

use betterlite_mcp::client::sessions::{client::SessionClient, run::run_with_session};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::ports::SessionError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::upstream_auth::stdio::build_stdio_env;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientRequest};

use crate::app::mcp::core::{McpCore, health::SessionCheck};
use crate::app::mcp::upstream::McpUpstream;

pub(in crate::app::mcp) fn bind(core: &McpCore, upstream: Option<&Arc<McpUpstream>>) {
    let health = Arc::clone(&core.health);
    if let Err(error) = core.registry.instructions.cache.set(health) {
        tracing::error!(%error, "MCP registry already has an instructions cache");
    }
    let target = upstream.map(Arc::downgrade);
    let probe: Box<SessionCheck> = Box::new(move |server, _headers, _timeout| {
        let client = target.as_ref().and_then(Weak::upgrade);
        Box::pin(async move {
            let live = client.ok_or(SessionError::Cancelled)?;
            initialize(&live, server).await
        })
    });
    if core.health_sources.sessions.set(probe).is_err() {
        tracing::error!("MCP health session already bound");
    }
}

async fn initialize(
    upstream: &McpUpstream,
    server: &MCPServer,
) -> Result<Option<String>, SessionError> {
    let clients = &upstream.clients;
    let headers = clients
        .environment
        .static_headers(server, None, false)
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    let mut request = ClientRequest {
        server,
        extra_headers: headers.unwrap_or_default(),
        mcp_auth_header: None,
        stdio_env: build_stdio_env(server, &[]),
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: &clients.settings.scalar_root_path,
        },
        protocol_override: None,
        subject_token: None,
    };
    let prepared = clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    let fetcher = &upstream.listing.fetcher;
    let mut session = SessionClient {
        runtime: Arc::clone(&fetcher.runtime),
        auth: prepared.auth,
        settings: prepared.settings,
        tracker: fetcher.tracker.clone(),
        caller_cancelled: fetcher.cancelled.clone(),
        last_initialize_instructions: None,
    };
    run_with_session(&mut session, async |_session| Ok(()), true)
        .await
        .map_err(|error| SessionError::Failed(error.to_string()))?;
    Ok(session.last_initialize_instructions)
}
