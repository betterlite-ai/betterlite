use super::{ClientError, ClientRequest, UpstreamClients};
use crate::mcp::upstream_auth::Headers;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport, MCPUpstreamProtocol};
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sessions::client::SessionSettings;
use betterlite_mcp::client::sessions::negotiate::{
    Callback, Callbacks, ClientCapabilities, LegacyVersion, ProtocolVersion,
};
use betterlite_mcp::client::sessions::transport::TransportType;
use betterlite_mcp::credentials::{McpAuthType, McpClient};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret as _;
use std::collections::BTreeSet;
use std::time::Duration;
pub(super) fn base_client(
    clients: &UpstreamClients,
    server: &MCPServer,
    headers: Headers,
) -> Result<McpClient, ClientError> {
    let timeout = server
        .fields
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()?
        .unwrap_or(clients.settings.timeout);
    Ok(McpClient {
        server_url: if server.fields.transport == MCPTransport::Stdio {
            String::new()
        } else {
            server.fields.url.clone().unwrap_or_default()
        },
        auth_type: client_auth_type(server.fields.auth_type),
        timeout,
        auth_header_name: None,
        extra_headers: headers
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect(),
        resolved_auth: None,
        aws_auth: None,
        boxed_aws_auth: None,
        auth_value: None,
        credential_slot: None,
    })
}

pub(super) fn session_settings(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ClientRequest<'_>,
) -> SessionSettings {
    let (callbacks, handlers) = callbacks(clients, server, request);
    let transport_type = match server.fields.transport {
        MCPTransport::Sse => TransportType::Sse,
        MCPTransport::Http => TransportType::Http,
        MCPTransport::Stdio => TransportType::Stdio,
    };
    SessionSettings {
        transport_type,
        stdio: None,
        environment: clients.settings.environment.clone(),
        npm_cache_dir: clients.settings.npm_cache_dir.clone(),
        tls: clients.settings.tls.clone(),
        protocol_version: protocol(request.protocol_override.or(server.fields.protocol_version)),
        client_version: clients.settings.client_version.clone(),
        callbacks,
        handlers,
    }
}

const fn client_auth_type(auth_type: Option<MCPAuth>) -> McpAuthType {
    match auth_type {
        Some(MCPAuth::ApiKey) => McpAuthType::ApiKey,
        Some(MCPAuth::BearerToken) => McpAuthType::BearerToken,
        Some(MCPAuth::Basic) => McpAuthType::Basic,
        Some(MCPAuth::Authorization) => McpAuthType::Authorization,
        Some(MCPAuth::Oauth2) => McpAuthType::Oauth2,
        Some(MCPAuth::Token) => McpAuthType::Token,
        Some(MCPAuth::Oauth2TokenExchange) => McpAuthType::Oauth2TokenExchange,
        None
        | Some(
            MCPAuth::None
            | MCPAuth::AwsSigv4
            | MCPAuth::Oauth2IdJag
            | MCPAuth::TruePassthrough
            | MCPAuth::OauthDelegate,
        ) => McpAuthType::None,
    }
}

fn callbacks(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ClientRequest<'_>,
) -> (Callbacks, ServerRequestHandlers) {
    let caller = CallerCapture {
        user_api_key_auth: request.caller.auth.cloned(),
        raw_headers: Some(
            request
                .caller
                .raw_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                .collect(),
        ),
        client_ip: request.caller.client_ip.map(str::to_owned),
    };
    let handlers = clients.services.callbacks.handlers(
        caller,
        ClientCapabilities {
            sampling: server.fields.allow_sampling,
            elicitation: server.fields.allow_elicitation,
        },
    );
    let mut kinds = BTreeSet::new();
    if server.fields.allow_sampling {
        kinds.insert(Callback::Sampling);
    }
    if server.fields.allow_elicitation {
        kinds.insert(Callback::Elicitation);
    }
    (Callbacks { kinds }, handlers)
}

const fn protocol(version: Option<MCPUpstreamProtocol>) -> ProtocolVersion {
    match version {
        None | Some(MCPUpstreamProtocol::Auto) => ProtocolVersion::Auto,
        Some(MCPUpstreamProtocol::Nov2024) => ProtocolVersion::Legacy(LegacyVersion::Nov2024),
        Some(MCPUpstreamProtocol::Mar2025) => ProtocolVersion::Legacy(LegacyVersion::Mar2025),
        Some(MCPUpstreamProtocol::Jun2025) => ProtocolVersion::Legacy(LegacyVersion::Jun2025),
        Some(MCPUpstreamProtocol::Nov2025) => ProtocolVersion::Legacy(LegacyVersion::Nov2025),
    }
}
