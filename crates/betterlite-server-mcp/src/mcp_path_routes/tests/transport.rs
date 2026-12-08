use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::request_context::allowlist::McpClientAllowlist;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::toolset_scope::ToolsetScopeError;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use secrecy::SecretString;

use crate::mcp::auth_challenge::probe::ProbeAnswer;
use crate::mcp::auth_challenge::{ChallengePorts, RequestScope};
use crate::mcp::gateway_server::OperationsPort;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::request_admission::Admitted;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_handler::errors::Failure;
use crate::mcp::transport_handler::shared::RequestFacts;
use crate::mcp::transport_handler::{AdmitRequest, McpForwardScope, McpTransport, TransportPorts};
use crate::mcp_path_routes::handler::relay_mcp_response;

const INITIALIZE_BODY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","#,
    r#""capabilities":{},"clientInfo":{"name":"route-test","version":"1.0"}}}"#
);

#[derive(Clone, Copy)]
struct UnusedOperations;

#[async_trait]
impl OperationsPort for UnusedOperations {
    async fn execute(
        &self,
        _operation: GatewayOperation,
        _context: &OperationContext,
        _host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError> {
        Err(GatewayError::Other {
            error_type: String::from("unused-operation"),
            message: String::from("the initialize test runs no operation"),
        })
    }
}

struct InitializePorts {
    versions: Vec<SpecVersion>,
    operations: UnusedOperations,
}

impl InitializePorts {
    fn new() -> Self {
        Self {
            versions: SpecVersion::ALL.to_vec(),
            operations: UnusedOperations,
        }
    }
}

impl ChallengePorts for InitializePorts {
    fn server_by_name(
        &self,
        _name: &str,
        _client_ip: Option<&str>,
    ) -> impl Future<Output = Result<Option<MCPServer>, McpHttpError>> + Send {
        ready(Ok(None))
    }

    fn ensure_discovered(
        &self,
        server: MCPServer,
    ) -> impl Future<Output = Result<MCPServer, McpHttpError>> + Send {
        ready(Ok(server))
    }

    fn has_user_oauth_token(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, McpHttpError>> + Send {
        ready(Ok(false))
    }

    fn preflight_token_exchange(
        &self,
        _server: &MCPServer,
        _oauth2_headers: Option<&BTreeMap<String, SecretString>>,
        _auth: Option<&UserAPIKeyAuth>,
        _raw_headers: Option<&HeaderMap>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        ready(Ok(()))
    }

    fn token_exchange_challenge(
        &self,
        _server: &MCPServer,
        _root_path: &str,
    ) -> impl Future<Output = McpHttpError> + Send {
        ready(McpHttpError {
            status: 401,
            detail: JsonValue::String(String::from("Unauthorized")),
            headers: Vec::new(),
        })
    }

    fn allowed_servers(
        &self,
        _scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, McpHttpError>> + Send {
        ready(Ok(Vec::new()))
    }

    fn refuse_empty_initialize(
        &self,
        _allowed: &[MCPServer],
        _scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        ready(Ok(()))
    }

    fn cache_instructions(
        &self,
        _server: &MCPServer,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        ready(Ok(()))
    }

    fn merge_instructions(
        &self,
        _allowed: &[MCPServer],
    ) -> impl Future<Output = Result<Option<String>, McpHttpError>> + Send {
        ready(Ok(None))
    }

    fn probe(
        &self,
        _url: &str,
        _authorization: &SecretString,
        _timeout: Duration,
    ) -> impl Future<Output = ProbeAnswer> + Send {
        ready(ProbeAnswer {
            status: 200,
            www_authenticate: None,
        })
    }
}

fn test_auth() -> UserAPIKeyAuth {
    let encoded = r#"{"api_key":"sk-test-key","user_id":"test-user"}"#;
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(encoded).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

impl TransportPorts for InitializePorts {
    type Operations = UnusedOperations;

    fn admit(
        &self,
        _request: AdmitRequest<'_>,
    ) -> impl Future<Output = Result<Admitted, Failure>> + Send {
        ready(Ok(Admitted {
            auth: test_auth(),
            mcp_auth_header: None,
            mcp_servers: None,
            mcp_server_auth_headers: BTreeMap::new(),
            oauth2_headers: BTreeMap::new(),
            raw_headers: Vec::new(),
        }))
    }

    fn client_ip(&self, _parts: &Parts) -> Option<String> {
        Some(String::from("203.0.113.9"))
    }

    fn request_facts(&self, parts: &Parts) -> RequestFacts {
        RequestFacts {
            base_url: String::from("https://proxy.test"),
            route_path: parts.uri.path().to_owned(),
            root_path: String::new(),
        }
    }

    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        _toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ToolsetScopeError>> + Send {
        ready(Ok(auth.clone()))
    }

    fn toolset_server_ids(
        &self,
        _toolset_id: &str,
    ) -> impl Future<Output = Result<BTreeSet<String>, ToolsetScopeError>> + Send {
        ready(Ok(BTreeSet::new()))
    }

    fn client_allowlist(&self) -> Option<McpClientAllowlist> {
        None
    }

    fn cors_origins(&self) -> Vec<String> {
        Vec::new()
    }

    fn configured_versions(&self) -> Vec<SpecVersion> {
        self.versions.clone()
    }

    fn operations(&self) -> Self::Operations {
        self.operations
    }
}

fn initialize_request() -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(INITIALIZE_BODY))
        .unwrap()
}

#[tokio::test]
async fn the_transport_forwards_through_the_stream_handler() {
    let transport = McpTransport::new(InitializePorts::new());
    let response = relay_mcp_response(
        &transport,
        initialize_request(),
        "/mcp",
        Some("/mcp"),
        McpForwardScope::None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("mcp-session-id"));
}
