use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::ptr::addr_eq;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::client::{SessionClient, SessionSettings};
use betterlite_mcp::client::sessions::negotiate::Callbacks;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::client::tools::listing;
use betterlite_mcp::credentials::{AuthValue, McpAuthType, McpClient};
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::names::add_server_prefix_to_name;
use betterlite_mcp::server_utils::prefixes::{
    PrefixPolicy, get_server_prefix, iter_known_server_prefixes, match_known_server_prefix,
};
use betterlite_mcp::tools::schemas::McpTool;
use secrecy::ExposeSecret as _;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::convert::{ConfiguredServer, LISTING_TIMEOUT};

#[derive(Debug, Error)]
pub enum McpServiceError {
    #[error("The key is not allowed to access the requested MCP servers: {0}")]
    Denied(String),
}

// The outbound transports the session resolved once; every server session rides on them.
#[derive(Clone)]
pub struct McpTransports {
    pub proxy: Arc<ProxyPolicy>,
    pub tls: TlsPolicy,
}

// The session's MCP servers behind the ports discovery and execution read.
#[derive(Clone)]
pub(crate) struct McpService {
    runtime: Arc<SdkRuntime>,
    pub(crate) servers: Vec<ConfiguredServer>,
    proxy: Arc<ProxyPolicy>,
    tls: TlsPolicy,
    policy: PrefixPolicy,
    pub(crate) clock: fn() -> i64,
    pub(crate) tracker: TaskTracker,
    pub(crate) cancelled: CancellationToken,
}

impl McpService {
    pub(crate) fn for_call(&self, cancelled: CancellationToken) -> Self {
        let mut service = self.clone();
        service.cancelled = cancelled;
        service.tracker = TaskTracker::default();
        service.runtime = Arc::new(SdkRuntime::new(
            HttpBase {
                proxy: Arc::clone(&self.proxy),
                tls: self.tls.clone(),
            },
            Arc::new(McpBodyCapture),
            service.tracker.clone(),
            SDK_SHUTDOWN,
        ));
        service
    }

    pub(crate) fn new(
        transports: &McpTransports,
        servers: Vec<ConfiguredServer>,
        clock: fn() -> i64,
    ) -> Self {
        // The owner tracks workers; for_call gives each worker its own session cleanup scope.
        let tracker = TaskTracker::default();
        let runtime = SdkRuntime::new(
            HttpBase {
                proxy: Arc::clone(&transports.proxy),
                tls: transports.tls.clone(),
            },
            Arc::new(McpBodyCapture),
            tracker.clone(),
            SDK_SHUTDOWN,
        );
        Self {
            runtime: Arc::new(runtime),
            servers,
            proxy: Arc::clone(&transports.proxy),
            tls: transports.tls.clone(),
            policy: PrefixPolicy::default(),
            clock,
            tracker,
            cancelled: CancellationToken::default(),
        }
    }

    pub(crate) fn session(
        &self,
        server: &ConfiguredServer,
        auth: Option<ServerAuthHeader>,
        raw: Option<&BTreeMap<String, String>>,
    ) -> SessionClient<SdkRuntime> {
        let mut credential = McpClient::new(
            server.url.clone(),
            server.auth_type,
            None,
            server.auth_header_name.clone(),
            server_headers(server, raw),
            server.timeout,
            None,
            None,
        );
        let chosen = match auth {
            Some(ServerAuthHeader::PerServer(per_server)) => Some(AuthValue::Headers(per_server)),
            Some(ServerAuthHeader::Shared(shared)) => Some(AuthValue::Text(shared)),
            None => server.auth_value.clone(),
        };
        if let Some(value) = chosen {
            credential.update_auth_value(value);
        }
        SessionClient {
            runtime: Arc::clone(&self.runtime),
            auth: credential,
            settings: self.session_settings(server),
            tracker: self.tracker.clone(),
            caller_cancelled: self.cancelled.clone(),
            last_initialize_instructions: None,
        }
    }

    fn session_settings(&self, server: &ConfiguredServer) -> SessionSettings {
        SessionSettings {
            transport_type: server.transport,
            stdio: None,
            environment: BTreeMap::new(),
            npm_cache_dir: String::new(),
            tls: self.tls.clone(),
            protocol_version: server.protocol_version,
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
            callbacks: Callbacks::default(),
            handlers: ServerRequestHandlers::default(),
        }
    }

    // _get_allowed_mcp_servers_from_mcp_server_names, with the loud denial kept for a scoped request.
    pub(crate) fn select(
        &self,
        names: Option<&[String]>,
        authenticated: bool,
    ) -> Result<Vec<&ConfiguredServer>, McpServiceError> {
        let Some(scoped) = names else {
            return Ok(self.servers.iter().collect());
        };
        let mut selected: Vec<&ConfiguredServer> = Vec::new();
        for name in scoped {
            if let Some(found) = self.find(name)
                && !selected.iter().any(|server| addr_eq(*server, found))
            {
                selected.push(found);
            }
        }
        if selected.is_empty() && authenticated && !scoped.is_empty() && !self.servers.is_empty() {
            return Err(McpServiceError::Denied(scoped.join(", ")));
        }
        Ok(selected)
    }

    // _server_answers_to: every spelling a server answers to, compared without case.
    pub(crate) fn find(&self, name: &str) -> Option<&ConfiguredServer> {
        self.servers
            .iter()
            .find(|server| answers_to(&server.record, name, &self.policy))
    }

    pub(crate) fn server_for_tool(&self, name: &str) -> Option<&ConfiguredServer> {
        self.servers.iter().find(|server| {
            let prefixes = iter_known_server_prefixes(&server.record, &self.policy);
            match_known_server_prefix(name, &prefixes, &self.policy).is_some()
        })
    }

    pub(crate) async fn list_one(
        &self,
        server: &ConfiguredServer,
        auth: Option<ServerAuthHeader>,
        raw: Option<&BTreeMap<String, String>>,
    ) -> Vec<McpTool> {
        let prefix = get_server_prefix(&server.record, &self.policy);
        let mut client = self.session(server, auth, raw);
        let Ok(tools) = listing::list_tools(&mut client, LISTING_TIMEOUT, true).await else {
            return Vec::new();
        };
        let mut offered = filter_tools(tools, &server.record);
        for tool in &mut offered {
            tool.name = add_server_prefix_to_name(&tool.name, &prefix, &self.policy.separator);
        }
        offered
    }
}

// _prepare_mcp_server_headers: listed extra_headers only, and no caller bearer when the server resolves its own token.
fn server_headers(
    server: &ConfiguredServer,
    raw: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let strip_bearer = server.auth_type == McpAuthType::Oauth2
        || server.auth_type == McpAuthType::Oauth2TokenExchange;
    let mut headers = BTreeMap::new();
    for name in server
        .record
        .fields
        .extra_headers
        .as_deref()
        .unwrap_or_default()
    {
        if strip_bearer && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if let Some(request_headers) = raw
            && let Some((_, value)) = request_headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            headers.insert(name.clone(), value.clone());
        }
    }
    headers.extend(
        server
            .static_headers
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned())),
    );
    headers
}

fn answers_to(server: &MCPServer, name: &str, policy: &PrefixPolicy) -> bool {
    iter_known_server_prefixes(server, policy)
        .into_iter()
        .any(|known| known.eq_ignore_ascii_case(name))
}

// filter_tools_by_allowed_tools: a set allowlist keeps only its names, a set denylist drops its names.
fn filter_tools(tools: Vec<McpTool>, server: &MCPServer) -> Vec<McpTool> {
    tools
        .into_iter()
        .filter(|tool| tool_permitted(tool, server))
        .collect()
}

fn tool_permitted(tool: &McpTool, server: &MCPServer) -> bool {
    let allowed = server.fields.allowed_tools.as_deref();
    let disallowed = server
        .fields
        .disallowed_tools
        .as_deref()
        .unwrap_or_default();
    allowed.is_none_or(|names| names.contains(&tool.name)) && !disallowed.contains(&tool.name)
}

// The client relays a non-2xx JSON-RPC error body, so the bytes are kept whole; nothing here masks a preview.
struct McpBodyCapture;

impl ErrorCapture for McpBodyCapture {
    fn capture<'body>(
        &'body self,
        _exchange: Exchange,
        mut body: BodyChunks<'body>,
    ) -> Pin<Box<dyn Future<Output = CapturedBody> + Send + 'body>> {
        Box::pin(async move {
            let mut retained = Vec::new();
            while let Some(Ok(chunk)) = body.next_chunk().await {
                retained.extend(chunk);
            }
            CapturedBody {
                retained,
                preview: String::new(),
            }
        })
    }
}
