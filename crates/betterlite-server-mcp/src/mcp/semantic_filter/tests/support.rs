use std::collections::{BTreeMap, HashMap};
use std::future::{Future, poll_fn, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use crate::mcp::tool_listing::OwnerStore;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::discovery_slots::error::DiscoveryUnavailable;
use betterlite_mcp::outbound_credentials::collaborators::BoxFuture;
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::registry::ToolRegistry;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_prompts::arguments::json::Object;
use betterlite_redact::secret::Redactor;
use betterlite_router::semantic_math::DIMENSION_PROBE_TEXT;
use betterlite_semantic::{EmbedError, Embedder, Vector};
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use tokio::sync::{Barrier, RwLock};

use crate::mcp::oauth_caches::MCPOAuth2TokenCache;
use crate::mcp::outbound_credentials::WallClock;
use crate::mcp::outbound_credentials::client_credentials::token_post::{
    M2mTokenEndpointPost, TokenEndpointOutcome,
};
use crate::mcp::search_handlers::ports::RouterEmbedders;
use crate::mcp::semantic_filter::catalog::ToolCatalog;
use crate::mcp::semantic_filter::tool::SemanticTool;
use crate::mcp::semantic_filter::{FilterEncoders, SemanticFilterSettings, SemanticMCPToolFilter};
use crate::mcp::tool_listing::ToolListing;
use crate::mcp::tool_listing::error::Failure;
use crate::mcp::tool_listing::fetch::{FetchedTools, ToolFetcher};
use crate::mcp::upstream_client::PreparedClient;
use crate::mcp::upstream_client::ports::{AwsSigner, CallbackFactory, Discovery};
use crate::mcp::upstream_client::{Services, Settings, UpstreamClients};

#[derive(Clone, Debug)]
pub(crate) enum ReplayFailure {
    Http { status_code: u16, detail: String },
    Other(String),
}

#[derive(Clone)]
pub(crate) struct FixedEmbedder {
    vectors: Arc<HashMap<String, Vector>>,
    failure: Option<(String, ReplayFailure)>,
    drop_vectors: usize,
    duplicate: Option<String>,
    pub(crate) batches: Arc<Mutex<Vec<Vec<String>>>>,
}

impl FixedEmbedder {
    fn from_parts(
        vectors: &[(&str, &[f64])],
        failure: Option<(String, ReplayFailure)>,
        drop_vectors: usize,
        duplicate: Option<String>,
    ) -> Self {
        let by_text = vectors
            .iter()
            .map(|(text, vector)| ((*text).to_owned(), vector.to_vec()))
            .collect();
        Self {
            vectors: Arc::new(by_text),
            failure,
            drop_vectors,
            duplicate,
            batches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn new(vectors: &[(&str, &[f64])]) -> Self {
        Self::from_parts(vectors, None, 0, None)
    }

    pub(crate) fn dropping(vectors: &[(&str, &[f64])], drop_vectors: usize) -> Self {
        Self::from_parts(vectors, None, drop_vectors, None)
    }

    pub(crate) fn duplicating(vectors: &[(&str, &[f64])], duplicate: &str) -> Self {
        Self::from_parts(vectors, None, 0, Some(duplicate.to_owned()))
    }

    pub(crate) fn failing(
        vectors: &[(&str, &[f64])],
        trigger: &str,
        failure: ReplayFailure,
    ) -> Self {
        Self::from_parts(vectors, Some((trigger.to_owned(), failure)), 0, None)
    }

    pub(crate) fn batches(&self) -> Vec<Vec<String>> {
        self.batches.lock().unwrap().clone()
    }
}

#[async_trait]
impl Embedder for FixedEmbedder {
    // the width probe is answered and left out of the batches; tests/encoders.rs records it
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        if texts == [DIMENSION_PROBE_TEXT] {
            return Ok(vec![vec![1.0_f64]]);
        }
        self.batches.lock().unwrap().push(texts.to_vec());
        if let Some((trigger, failure)) = &self.failure
            && texts.iter().any(|text| text == trigger)
        {
            return Err(match failure {
                ReplayFailure::Http {
                    status_code,
                    detail,
                } => EmbedError::Http {
                    status_code: *status_code,
                    detail: detail.clone(),
                },
                ReplayFailure::Other(message) => EmbedError::Other(message.clone()),
            });
        }
        let mut vectors = Vec::with_capacity(texts.len());
        for text in texts {
            let vector = self
                .vectors
                .get(text)
                .cloned()
                .ok_or_else(|| EmbedError::Other(format!("no replay vector for {text}")))?;
            vectors.push(vector);
        }
        if let Some(duplicate) = &self.duplicate
            && texts.iter().any(|text| text == duplicate)
            && let Some(extra) = self.vectors.get(duplicate)
        {
            vectors.push(extra.clone());
        }
        vectors.truncate(vectors.len().saturating_sub(self.drop_vectors));
        Ok(vectors)
    }
}

pub(crate) struct FakeEmbedders {
    pub(crate) embedder: FixedEmbedder,
}

impl RouterEmbedders for FakeEmbedders {
    fn embedder(&self, _embedding_model: &str) -> Box<dyn Embedder> {
        Box::new(self.embedder.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DemoTool {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
}

impl DemoTool {
    pub(crate) fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: Some(description.to_owned()),
        }
    }
}

impl SemanticTool for DemoTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> String {
        self.description
            .clone()
            .unwrap_or_else(|| self.name.clone())
    }
}

pub(crate) async fn poll_pending_once<F>(mut future: Pin<&mut F>) -> bool
where
    F: Future + Send,
{
    poll_fn(|context| Poll::Ready(future.as_mut().poll(context).is_pending())).await
}

pub(crate) fn settings() -> SemanticFilterSettings {
    SemanticFilterSettings::new(String::from("test-embedding"))
}

pub(crate) fn filter_with(
    embedder: FixedEmbedder,
    settings: SemanticFilterSettings,
) -> SemanticMCPToolFilter {
    let encoders = FilterEncoders {
        embedding: Arc::new(FakeEmbedders {
            embedder: embedder.clone(),
        }),
        aembedding: Arc::new(FakeEmbedders { embedder }),
    };
    SemanticMCPToolFilter::new(settings, encoders)
}

pub(crate) fn gateway_tool(name: &str, description: &str) -> GatewayTool {
    GatewayTool {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        input_schema: None,
        title: None,
        execution: None,
        output_schema: None,
        icons: None,
        annotations: None,
        meta: None,
    }
}

pub(crate) struct StaticCatalog {
    pub(crate) servers: Vec<(String, Vec<GatewayTool>)>,
}

impl StaticCatalog {
    pub(crate) fn new(servers: Vec<(&str, Vec<GatewayTool>)>) -> Self {
        Self {
            servers: servers
                .into_iter()
                .map(|(id, tools)| (id.to_owned(), tools))
                .collect(),
        }
    }
}

#[async_trait]
impl ToolCatalog for StaticCatalog {
    async fn server_ids(&self) -> Vec<String> {
        self.servers.iter().map(|(id, _)| id.clone()).collect()
    }

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool> {
        match self.servers.iter().find(|(id, _)| id == server_id) {
            Some((_, tools)) => tools.clone(),
            None => Vec::new(),
        }
    }
}

pub(crate) struct EmptyCatalog;

#[async_trait]
impl ToolCatalog for EmptyCatalog {
    async fn server_ids(&self) -> Vec<String> {
        Vec::new()
    }

    async fn tools_for_server(&self, _server_id: &str) -> Vec<GatewayTool> {
        Vec::new()
    }
}

pub(crate) struct BarrierCatalog {
    pub(crate) ids: Vec<String>,
    pub(crate) barrier: Arc<Barrier>,
}

#[async_trait]
impl ToolCatalog for BarrierCatalog {
    async fn server_ids(&self) -> Vec<String> {
        self.ids.clone()
    }

    async fn tools_for_server(&self, server_id: &str) -> Vec<GatewayTool> {
        self.barrier.wait().await;
        vec![gateway_tool(server_id, "a tool on this server")]
    }
}

struct DemoDiscovery;

impl Discovery for DemoDiscovery {
    fn resolve<'call>(
        &'call self,
        server: &'call MCPServer,
    ) -> BoxFuture<'call, Result<MCPServer, DiscoveryUnavailable>> {
        let resolved = server.clone();
        Box::pin(async move { Ok(resolved) })
    }
}

struct DemoAws;

impl AwsSigner for DemoAws {
    fn signer(
        &self,
        _settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        Box::pin(async { Err(McpSigV4Error::NoCredentials) })
    }
}

struct DemoCallbacks;

impl CallbackFactory for DemoCallbacks {
    fn handlers(
        &self,
        _caller: CallerCapture<UserAPIKeyAuth>,
        _enabled: ClientCapabilities,
    ) -> ServerRequestHandlers {
        ServerRequestHandlers::default()
    }
}

struct DemoClock;

impl WallClock for DemoClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
}

struct DemoPost;

#[async_trait]
impl M2mTokenEndpointPost for DemoPost {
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

fn demo_clients() -> UpstreamClients {
    let services = Services {
        credentials: UpstreamCredentialProvider {
            collaborators: Collaborators::default(),
        },
        discovery: Box::new(DemoDiscovery),
        legacy: Arc::new(
            MCPOAuth2TokenCache::new(Arc::new(DemoPost), Arc::new(DemoClock)).unwrap(),
        ),
        callbacks: Box::new(DemoCallbacks),
        signer: Arc::new(JwtSignerSlot::new()),
        aws: Box::new(DemoAws),
    };
    let settings = Settings {
        stdio: PayloadRules::default().stdio,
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

pub(crate) struct CachelessInstructions;

impl ServerInstructions for CachelessInstructions {
    fn remember_instructions(&self, _server_id: &str, _instructions: Option<&str>) {}

    async fn ensure_instructions_cached(&self, _server: &MCPServer) {}

    fn instructions_are_ready(&self, _server: &MCPServer) -> bool {
        false
    }

    fn last_probe_within_cooldown(&self, _server_id: &str) -> bool {
        false
    }

    fn record_instructions_probe(&self, _server_id: &str) {}
}

pub(crate) struct SingleToolFetcher;

impl ToolFetcher for SingleToolFetcher {
    fn fetch(
        &self,
        _client: PreparedClient,
        _timeout: Duration,
    ) -> impl Future<Output = Result<FetchedTools, Failure>> + Send {
        ready(Ok(FetchedTools {
            tools: vec![McpTool {
                name: "search".to_owned(),
                description: Some("upstream search".to_owned()),
                input_schema: Some(Object::new()),
                extra: Object::new(),
            }],
            instructions: None,
        }))
    }
}

pub(crate) fn listing_with_one_server() -> ToolListing<SingleToolFetcher, CachelessInstructions> {
    let record: MCPServer = serde_json::from_str(
        r#"{"server_id":"s","name":"sample","transport":"http","url":"https://upstream.test/mcp"}"#,
    )
    .unwrap();
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![record],
        Vec::new(),
    );
    ToolListing {
        clients: Arc::new(demo_clients()),
        fetcher: SingleToolFetcher,
        instructions: CachelessInstructions,
        registry: Arc::new(RwLock::new(registry)),
        local_tools: Arc::new(ToolRegistry::default()),
        owners: OwnerStore::default(),
        prefix_policy: PrefixPolicy::default(),
        timeout: Duration::from_secs(30),
        clock: Arc::new(DemoClock),
        redactor: Redactor::new(16).unwrap(),
    }
}
