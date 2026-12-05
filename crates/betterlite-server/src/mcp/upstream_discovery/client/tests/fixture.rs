#![cfg(test)]
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities as EnabledCallbacks;

use crate::mcp::oauth_caches::MCPOAuth2TokenCache;
use crate::mcp::outbound_credentials::WallClock;
use crate::mcp::outbound_credentials::client_credentials::token_post::{
    M2mTokenEndpointPost, TokenEndpointOutcome,
};
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_client::ports::{AwsSigner, CallbackFactory, Discovery};
use crate::mcp::upstream_client::{Caller, ClientRequest, Services, Settings, UpstreamClients};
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

struct Ports;
impl Discovery for Ports {
    fn resolve<'call>(
        &'call self,
        server: &'call MCPServer,
    ) -> BoxFuture<'call, Result<MCPServer, DiscoveryUnavailable>> {
        Box::pin(async move { Ok(server.clone()) })
    }
}
impl AwsSigner for Ports {
    fn signer(
        &self,
        _settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        Box::pin(async { Err(McpSigV4Error::NoCredentials) })
    }
}
impl CallbackFactory for Ports {
    fn handlers(
        &self,
        _caller: CallerCapture<UserAPIKeyAuth>,
        _enabled: EnabledCallbacks,
    ) -> ServerRequestHandlers {
        ServerRequestHandlers::default()
    }
}
impl WallClock for Ports {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
}
#[async_trait]
impl M2mTokenEndpointPost for Ports {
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

pub(super) fn server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"s","name":"sample","transport":"http","is_byok":true,"url":"https://upstream.test/mcp"}"#).unwrap()
}
fn upstream() -> UpstreamClients {
    let services = Services {
        credentials: UpstreamCredentialProvider {
            collaborators: Collaborators::default(),
        },
        discovery: Box::new(Ports),
        legacy: Arc::new(MCPOAuth2TokenCache::new(Arc::new(Ports), Arc::new(Ports)).unwrap()),
        callbacks: Box::new(Ports),
        signer: Arc::new(JwtSignerSlot::new()),
        aws: Box::new(Ports),
    };
    let settings = settings();
    UpstreamClients::new(services, settings, None, Arc::new(TokioClock))
}
fn settings() -> Settings {
    let stdio = PayloadRules::default().stdio;
    Settings {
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
    }
}
pub(super) fn request(server: &MCPServer) -> ClientRequest<'_> {
    ClientRequest {
        server,
        mcp_auth_header: None,
        extra_headers: Headers::new(),
        stdio_env: None,
        subject_token: None,
        caller: Caller {
            auth: None,
            raw_headers: &[],
            client_ip: None,
            root_path: "",
        },
        protocol_override: None,
    }
}

use super::super::LiveClients;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::mcp_client_resources::settings::ResourceSettings;
use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use tokio_util::{
    sync::CancellationToken,
    task::{LocalPoolHandle, TaskTracker},
};
impl ErrorCapture for Ports {
    fn capture<'body>(
        &'body self,
        _exchange: Exchange,
        _body: BodyChunks<'body>,
    ) -> BoxFuture<'body, CapturedBody> {
        Box::pin(async {
            CapturedBody {
                retained: Vec::new(),
                preview: String::new(),
            }
        })
    }
}
pub(super) fn clients() -> LiveClients {
    let upstream = Arc::new(upstream());
    let base = HttpBase {
        proxy: Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap()),
        tls: upstream.settings.tls.clone(),
    };
    let tasks = TaskTracker::new();
    LiveClients {
        upstream,
        runtime: Arc::new(SdkRuntime::new(
            base,
            Arc::new(Ports),
            tasks.clone(),
            SDK_SHUTDOWN,
        )),
        tasks,
        local: LocalPoolHandle::new(1),
        shutdown: CancellationToken::new(),
        resources: ResourceSettings {
            listing_timeout: Duration::from_secs(30),
        },
    }
}
