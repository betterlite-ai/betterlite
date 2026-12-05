use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_core::api::chat_mcp_plans::records::ChatMcpPlansInput;
use betterlite_core::api::responses_mcp_discovery::records::DiscoveryRequest;
use betterlite_core::api::responses_mcp_selection::tools::McpToolConfig;
use betterlite_mcp::client::sessions::negotiate::ProtocolVersion;
use betterlite_mcp::client::sessions::transport::TransportType;
use betterlite_mcp::credentials::{AuthValue, McpAuthType};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat::ToolCall;
use betterlite_prompts::arguments::json::Object;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::completion_call::error::CompletionCallError;
use crate::completion_request::call::PreparedCall;

use super::error::McpLoopSetupError;

// LiteLLM's MCPClient defaults: 60s per request, 30s for one tools/list.
pub(crate) const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const LISTING_TIMEOUT: Duration = Duration::from_secs(30);

// One entry of the session's mcp_servers map, with LiteLLM's MCPServer field names.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerSettings {
    pub alias: Option<String>,
    pub server_name: Option<String>,
    pub server_id: Option<String>,
    pub url: Option<String>,
    pub transport: Option<TransportType>,
    pub auth_type: Option<AuthType>,
    pub auth_value: Option<AuthValueSetting>,
    pub authentication_token: Option<SecretString>,
    pub auth_header_name: Option<String>,
    pub timeout: Option<f64>,
    pub extra_headers: Option<Vec<String>>,
    pub static_headers: Option<BTreeMap<String, SecretString>>,
    pub protocol_version: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    #[default]
    None,
    ApiKey,
    BearerToken,
    Basic,
    Authorization,
    Oauth2,
    Token,
    Oauth2TokenExchange,
    AwsSigv4,
    Oauth2IdJag,
    TruePassthrough,
    OauthDelegate,
}

// auth_value is LiteLLM's either-or: a token text or a header map.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AuthValueSetting {
    Text(SecretString),
    Headers(BTreeMap<String, SecretString>),
}

// One MCP server this session can reach, with everything the native client needs to open a session.
#[derive(Clone)]
pub(crate) struct ConfiguredServer {
    pub(crate) record: MCPServer,
    pub(crate) url: String,
    pub(crate) transport: TransportType,
    pub(crate) auth_type: McpAuthType,
    pub(crate) auth_value: Option<AuthValue>,
    pub(crate) auth_header_name: Option<String>,
    pub(crate) static_headers: BTreeMap<String, SecretString>,
    pub(crate) timeout: Duration,
    pub(crate) protocol_version: ProtocolVersion,
}

pub(crate) fn resolve_servers(
    settings: BTreeMap<String, McpServerSettings>,
) -> Result<Vec<ConfiguredServer>, McpLoopSetupError> {
    let mut servers = Vec::with_capacity(settings.len());
    for (name, entry) in settings {
        servers.push(ConfiguredServer::build(name, entry)?);
    }
    Ok(servers)
}

impl ConfiguredServer {
    fn build(name: String, mut entry: McpServerSettings) -> Result<Self, McpLoopSetupError> {
        let Some(url) = entry.url.take().filter(|url| !url.is_empty()) else {
            return Err(McpLoopSetupError::MissingUrl { server: name });
        };
        let transport = entry.transport.unwrap_or_default();
        if transport == TransportType::Stdio {
            return Err(McpLoopSetupError::Unsupported {
                server: name,
                feature: "transport",
                value: String::from("stdio"),
            });
        }
        let auth_type = auth_kind(entry.auth_type.unwrap_or_default(), &name)?;
        let timeout = resolve_timeout(entry.timeout, &name)?;
        let record = server_record(&name, &entry, &url, transport)?;
        let protocol_version = resolve_protocol_version(&entry, &name)?;
        // load_servers_from_config: authentication_token wins, auth_value is its fallback.
        let token_auth = entry
            .authentication_token
            .as_ref()
            .map(|token| AuthValue::Text(token.clone()));
        Ok(Self {
            record,
            url,
            transport,
            auth_type,
            auth_value: token_auth.or_else(|| {
                entry.auth_value.map(|setting| match setting {
                    AuthValueSetting::Text(text) => AuthValue::Text(text),
                    AuthValueSetting::Headers(headers) => AuthValue::Headers(headers),
                })
            }),
            auth_header_name: entry.auth_header_name,
            static_headers: entry.static_headers.unwrap_or_default(),
            timeout,
            protocol_version,
        })
    }
}

// One MCP server record in LiteLLM's own field names, built from a configured entry.
#[derive(Serialize)]
struct ServerRecord<'entry> {
    server_id: &'entry str,
    name: &'entry str,
    alias: Option<&'entry str>,
    server_name: &'entry str,
    url: &'entry str,
    transport: TransportType,
    authentication_token: Option<&'entry str>,
    allowed_tools: Option<&'entry [String]>,
    disallowed_tools: Option<&'entry [String]>,
    extra_headers: Option<&'entry [String]>,
}

fn server_record(
    name: &str,
    entry: &McpServerSettings,
    url: &str,
    transport: TransportType,
) -> Result<MCPServer, McpLoopSetupError> {
    // The config map key is the server_name LiteLLM answers to and matches x-mcp-{name}-* against.
    let encoded = serde_json::to_value(ServerRecord {
        server_id: entry.server_id.as_deref().unwrap_or(name),
        name,
        alias: entry.alias.as_deref(),
        server_name: entry.server_name.as_deref().unwrap_or(name),
        url,
        transport,
        authentication_token: entry
            .authentication_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        allowed_tools: entry.allowed_tools.as_deref(),
        disallowed_tools: entry.disallowed_tools.as_deref(),
        extra_headers: entry.extra_headers.as_deref(),
    })
    .map_err(|error| McpLoopSetupError::Invalid {
        server: name.to_owned(),
        feature: "server settings",
        value: error.to_string(),
    })?;
    serde_json::from_value(encoded).map_err(|error| McpLoopSetupError::Invalid {
        server: name.to_owned(),
        feature: "server settings",
        value: error.to_string(),
    })
}

fn resolve_protocol_version(
    entry: &McpServerSettings,
    server: &str,
) -> Result<ProtocolVersion, McpLoopSetupError> {
    let Some(text) = entry.protocol_version.as_deref() else {
        return Ok(ProtocolVersion::Auto);
    };
    ProtocolVersion::try_from(text.to_owned()).map_err(|_error| McpLoopSetupError::Invalid {
        server: server.to_owned(),
        feature: "protocol_version",
        value: text.to_owned(),
    })
}

fn auth_kind(kind: AuthType, server: &str) -> Result<McpAuthType, McpLoopSetupError> {
    match kind {
        AuthType::None => Ok(McpAuthType::None),
        AuthType::ApiKey => Ok(McpAuthType::ApiKey),
        AuthType::BearerToken => Ok(McpAuthType::BearerToken),
        AuthType::Basic => Ok(McpAuthType::Basic),
        AuthType::Authorization => Ok(McpAuthType::Authorization),
        AuthType::Oauth2 => Ok(McpAuthType::Oauth2),
        AuthType::Token => Ok(McpAuthType::Token),
        AuthType::Oauth2TokenExchange => Ok(McpAuthType::Oauth2TokenExchange),
        AuthType::AwsSigv4 => unsupported_auth(server, "aws_sigv4"),
        AuthType::Oauth2IdJag => unsupported_auth(server, "oauth2_id_jag"),
        AuthType::TruePassthrough => unsupported_auth(server, "true_passthrough"),
        AuthType::OauthDelegate => unsupported_auth(server, "oauth_delegate"),
    }
}

fn unsupported_auth<T>(server: &str, name: &str) -> Result<T, McpLoopSetupError> {
    Err(McpLoopSetupError::Unsupported {
        server: server.to_owned(),
        feature: "auth_type",
        value: name.to_owned(),
    })
}

fn resolve_timeout(timeout: Option<f64>, server: &str) -> Result<Duration, McpLoopSetupError> {
    let Some(seconds) = timeout else {
        return Ok(CLIENT_TIMEOUT);
    };
    Duration::try_from_secs_f64(seconds).map_err(|_error| McpLoopSetupError::Invalid {
        server: server.to_owned(),
        feature: "timeout",
        value: seconds.to_string(),
    })
}

pub(crate) fn plan_input(
    call: &PreparedCall,
) -> Result<ChatMcpPlansInput<Json>, CompletionCallError> {
    let messages: Vec<ChatMessage> = serde_json::from_value(serde_json::to_value(&call.messages)?)?;
    let tools: Option<Vec<McpToolConfig>> = match call.tools.as_ref() {
        None => None,
        Some(tools) => Some(serde_json::from_value(serde_json::to_value(tools)?)?),
    };
    let request: DiscoveryRequest<Json> =
        serde_json::from_value(serde_json::to_value(&call.kwargs)?)?;
    let mock_tool_calls: Option<Vec<ToolCall>> = match call.kwargs.get("mock_tool_calls") {
        None | Some(Json::Null) => None,
        Some(value) => Some(serde_json::from_value(serde_json::to_value(value)?)?),
    };
    let mut parameters: Object = serde_json::from_value(serde_json::to_value(&call.kwargs)?)?;
    parameters.shift_remove("mock_tool_calls");
    Ok(ChatMcpPlansInput {
        model: call.model.clone(),
        messages,
        tools,
        request,
        permission_context: None,
        stream: call.stream,
        mock_tool_calls,
        parameters,
    })
}
