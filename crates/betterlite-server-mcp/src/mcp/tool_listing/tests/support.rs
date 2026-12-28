#![cfg(test)]
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities as EnabledCallbacks;

use crate::mcp::oauth_caches::MCPOAuth2TokenCache;
use crate::mcp::outbound_credentials::WallClock;
use crate::mcp::outbound_credentials::client_credentials::token_post::{
    M2mTokenEndpointPost, TokenEndpointOutcome,
};
use crate::mcp::upstream_client::ports::{AwsSigner, CallbackFactory, Discovery};
use crate::mcp::upstream_client::{Services, Settings, UpstreamClients};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::discovery_slots::{clock::TokioClock, error::DiscoveryUnavailable};
use betterlite_mcp::outbound_credentials::collaborators::BoxFuture;
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_record::MCPServer;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

struct DiscoveryRecord;
impl Discovery for DiscoveryRecord {
    fn resolve<'call>(
        &'call self,
        server: &'call MCPServer,
    ) -> BoxFuture<'call, Result<MCPServer, DiscoveryUnavailable>> {
        let resolved = server.clone();
        Box::pin(async move { Ok(resolved) })
    }
}
pub(super) struct NoAws;
impl AwsSigner for NoAws {
    fn signer(
        &self,
        _settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        Box::pin(async { Err(McpSigV4Error::NoCredentials) })
    }
}
pub(super) struct NoCallbacks;
impl CallbackFactory for NoCallbacks {
    fn handlers(
        &self,
        _caller: CallerCapture<UserAPIKeyAuth>,
        _enabled: EnabledCallbacks,
    ) -> ServerRequestHandlers {
        ServerRequestHandlers::default()
    }
}
struct FixedClock;
impl WallClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
}
struct NoPost;
#[async_trait]
impl M2mTokenEndpointPost for NoPost {
    async fn post(
        &self,
        _url: &str,
        _form: &[(String, SecretString)],
        _headers: &[(String, SecretString)],
    ) -> TokenEndpointOutcome {
        TokenEndpointOutcome::Unreachable {
            detail: "test has no token endpoint".to_owned(),
        }
    }
}

pub(super) fn record(extra: &str) -> MCPServer {
    serde_json::from_str(&format!(r#"{{"server_id":"s","name":"sample","transport":"http","url":"https://upstream.test/mcp"{extra}}}"#)).unwrap()
}
pub(super) fn clients() -> UpstreamClients {
    let services = Services {
        credentials: UpstreamCredentialProvider {
            collaborators: Collaborators::default(),
        },
        discovery: Box::new(DiscoveryRecord),
        legacy: Arc::new(MCPOAuth2TokenCache::new(Arc::new(NoPost), Arc::new(FixedClock)).unwrap()),
        callbacks: Box::new(NoCallbacks),
        signer: Arc::new(JwtSignerSlot::new()),
        aws: Box::new(NoAws),
    };
    let mut stdio = PayloadRules::default().stdio;
    stdio.enabled = true;
    let settings = Settings {
        stdio,
        npm_cache_dir: "/cache".to_owned(),
        timeout: Duration::from_secs(60),
        environment: BTreeMap::new(),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "test".to_owned(),
        },
        client_version: "test-version".to_owned(),
        scalar_root_path: String::new(),
        proxy_base_url: None,
    };
    UpstreamClients::new(services, settings, None, Arc::new(TokioClock))
}

use super::super::{
    ToolListing,
    error::Failure,
    fetch::{FetchedTools, ToolFetcher},
};
use crate::mcp::upstream_client::PreparedClient;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Object;
use betterlite_redact::secret::Redactor;
use std::io::{Error, ErrorKind};
use std::sync::Mutex;
use tokio::sync::RwLock;
use tokio::time::sleep;

#[derive(Default)]
pub(super) struct Instructions(pub Mutex<BTreeMap<String, String>>);
impl ServerInstructions for Instructions {
    fn remember_instructions(&self, server_id: &str, instructions: Option<&str>) {
        if let Some(text) = instructions {
            self.0
                .lock()
                .unwrap()
                .insert(server_id.to_owned(), text.to_owned());
        }
    }
    async fn ensure_instructions_cached(&self, _server: &MCPServer) {}
    fn instructions_are_ready(&self, _server: &MCPServer) -> bool {
        false
    }
    fn last_probe_within_cooldown(&self, _id: &str) -> bool {
        false
    }
    fn record_instructions_probe(&self, _id: &str) {}
}

#[derive(Default)]
pub(super) struct Fetch {
    pub calls: Mutex<Vec<BTreeMap<String, String>>>,
}
impl ToolFetcher for Fetch {
    async fn fetch(
        &self,
        client: PreparedClient,
        _timeout: Duration,
    ) -> Result<FetchedTools, Failure> {
        self.calls.lock().unwrap().push(client.auth.auth_headers());
        if client.auth.server_url.ends_with("/fail") {
            return Err(Failure::Connection(Error::from(ErrorKind::ConnectionReset)));
        }
        if client.auth.server_url.ends_with("/slow") {
            sleep(Duration::from_secs(2)).await;
            assert_eq!(self.calls.lock().unwrap().len(), 3);
        }
        Ok(FetchedTools {
            tools: vec![McpTool {
                name: "search".to_owned(),
                description: Some("upstream".to_owned()),
                input_schema: Some(Object::new()),
                extra: Object::new(),
            }],
            instructions: Some("initialize instructions".to_owned()),
        })
    }
}

pub(super) fn listing(
    servers: Vec<MCPServer>,
) -> ToolListing<Fetch, Instructions, UpstreamClients> {
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    );
    ToolListing {
        clients: clients(),
        fetcher: Fetch::default(),
        instructions: Instructions::default(),
        registry: Arc::new(RwLock::new(registry)),
        local_tools: Arc::new(ToolRegistry::default()),
        owners: Mutex::new(ToolOwners::default()),
        prefix_policy: PrefixPolicy::default(),
        timeout: Duration::from_secs(30),
        clock: Arc::new(FixedClock),
        redactor: Redactor::new(16).unwrap(),
    }
}

pub(super) fn upstream_tools(names: &[&str]) -> Vec<McpTool> {
    names
        .iter()
        .map(|name| McpTool {
            name: (*name).to_owned(),
            description: Some("upstream".to_owned()),
            input_schema: Some(Object::new()),
            extra: Object::new(),
        })
        .collect()
}

pub(super) fn concurrent_service() -> ToolListing<Fetch, Instructions, UpstreamClients> {
    let mut slow = record("");
    slow.fields.url = Some("https://upstream.test/slow".to_owned());
    slow.fields.alias = Some("first".to_owned());
    let mut failed = slow.clone();
    failed.fields.server_id = "failed".to_owned();
    failed.fields.url = Some("https://upstream.test/fail".to_owned());
    let mut fast = record("");
    fast.fields.server_id = "fast".to_owned();
    fast.fields.alias = Some("last".to_owned());
    listing(vec![slow, failed, fast])
}

pub(super) fn assert_listing_headers(service: &ToolListing<Fetch, Instructions, UpstreamClients>) {
    let calls = service.fetcher.calls.lock().unwrap().clone();
    assert_eq!(calls.first().unwrap()["X-Specific"], "per-server");
    assert_eq!(calls.last().unwrap()["Authorization"], "Bearer global");
    assert_eq!(calls.last().unwrap()["X-Trace"], "trace");
    assert_eq!(
        service.instructions.0.lock().unwrap()["fast"],
        "initialize instructions"
    );
}
