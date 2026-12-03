#![cfg(test)]

mod cases;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_stored_contracts::{JsonValue, PinnedMCPTool};
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::acting::{ActingPorts, ToolsetRef};
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::{PrefixPolicy, get_server_prefix};
use betterlite_mcp::wire_compat::errors::{ServerListError, UpstreamAuthError};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;

use crate::mcp::catalog_guard::guard::{GuardrailCallContext, GuardrailFailure, GuardrailHook};
use crate::mcp::catalog_guard::prefix::PrefixPolicy as CatalogPrefixPolicy;
use crate::mcp::catalog_guard::types::MCPTool;

use super::flow::ToolListRequest;
use super::ports::{
    FaultOutcome, FaultTag, ListFault, OkOutcome, OkStatus, OutcomeWire, ServerOutcome,
    ServerToolsRequest, ToolListPorts,
};
use super::reply::ToolListReply;
use super::types::VirtualToolDefinition;
use super::{ScanSettings, ToolListState};

const ALPHA: &str = r#"{"server_id":"s1","name":"alpha","alias":"al","server_name":"alpha","transport":"http","mcp_info":{"server_name":"alpha"}}"#;
const BETA: &str = r#"{"server_id":"s2","name":"beta","server_name":"beta","transport":"http"}"#;
const RESTRICTED: &str = r#"{"server_id":"s3","name":"gamma","server_name":"gamma","transport":"http","available_on_public_internet":false}"#;
const OAUTH_V1: &str = r#"{"server_id":"s4","name":"delta","server_name":"delta","transport":"http","auth_type":"oauth2","is_byok":true}"#;
const PINNED: &str = r#"{"server_id":"s1","name":"alpha","alias":"al","server_name":"alpha","transport":"http","pinned_tools":{"echo":{"description":"old","input_schema":{"type":"string"}}},"tool_name_to_description":{"echo":"overridden"}}"#;

#[derive(Clone)]
enum FakeOutcome {
    Tools(Vec<MCPTool>),
    Fault(ListFault),
    Auth(UpstreamAuthError),
}

struct FakeDeps {
    outcomes: BTreeMap<String, FakeOutcome>,
    virtual_tools: Vec<VirtualToolDefinition>,
    reject: Option<RestAccessError>,
    allowed_servers: Vec<String>,
    permission_failure: Option<String>,
    toolset: Option<String>,
    filter_calls: AtomicUsize,
    credential_calls: AtomicUsize,
    cleared_fetches: AtomicUsize,
    guardrail_fetches: AtomicUsize,
    shared_auth: AtomicUsize,
    per_server_auth: AtomicUsize,
}

impl ToolListPorts for FakeDeps {
    fn list_server_tools(
        &self,
        request: ServerToolsRequest<'_>,
    ) -> impl Future<Output = Result<Vec<MCPTool>, super::error::ToolFetchError>> + Send {
        if request.server.fields.pinned_tools.is_none()
            && request.server.fields.tool_name_to_description.is_none()
        {
            self.cleared_fetches.fetch_add(1, Ordering::SeqCst);
        }
        if request.guardrails {
            self.guardrail_fetches.fetch_add(1, Ordering::SeqCst);
        }
        match &request.server_auth_header {
            Some(ServerAuthHeader::Shared(_)) => {
                self.shared_auth.fetch_add(1, Ordering::SeqCst);
            }
            Some(ServerAuthHeader::PerServer(_)) => {
                self.per_server_auth.fetch_add(1, Ordering::SeqCst);
            }
            None => {}
        }
        let result = match self.outcomes.get(&request.server.fields.server_id).cloned() {
            Some(FakeOutcome::Tools(tools)) => Ok(tools),
            Some(FakeOutcome::Fault(fault)) => {
                Err(super::error::ToolFetchError::Listed(ServerListError {
                    fault,
                    server_name: request.server.fields.name.clone(),
                }))
            }
            Some(FakeOutcome::Auth(mut error)) => {
                error.server_name = request.server.fields.name.clone();
                Err(super::error::ToolFetchError::UpstreamAuth(error))
            }
            None => Ok(Vec::new()),
        };
        std::future::ready(result)
    }

    fn filter_allowed_tools(&self, tools: Vec<MCPTool>, _server: &MCPServer) -> Vec<MCPTool> {
        self.filter_calls.fetch_add(1, Ordering::SeqCst);
        tools
            .into_iter()
            .filter(|tool| tool.name != "blocked")
            .collect()
    }

    fn filter_key_permissions(
        &self,
        tools: Vec<MCPTool>,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<MCPTool>, String>> + Send {
        self.filter_calls.fetch_add(1, Ordering::SeqCst);
        let result = match &self.permission_failure {
            Some(message) => Err(message.clone()),
            None => Ok(tools
                .into_iter()
                .filter(|tool| tool.name != "denied")
                .collect()),
        };
        std::future::ready(result)
    }

    fn classify_list_failure(&self, error: &super::error::ToolFetchError) -> ListFault {
        match error {
            super::error::ToolFetchError::UpstreamAuth(upstream) => ListFault {
                tag: if upstream.status_code == 403 {
                    FaultTag::Forbidden
                } else {
                    FaultTag::AuthRequired
                },
                status_code: Some(upstream.status_code),
            },
            super::error::ToolFetchError::Listed(listed) => listed.fault.clone(),
        }
    }

    fn list_fault_http_status(&self, fault: &ListFault) -> u16 {
        match fault.tag {
            FaultTag::AuthRequired => fault.status_code.unwrap_or(401),
            FaultTag::Forbidden => 403,
            FaultTag::Timeout => 504,
            FaultTag::Unreachable | FaultTag::UpstreamError => 502,
            FaultTag::Internal => 500,
        }
    }

    fn outcome_wire_value(&self, outcome: &ServerOutcome) -> OutcomeWire {
        match outcome {
            ServerOutcome::Ok { tool_count } => OutcomeWire::Ok(OkOutcome {
                status: OkStatus::Ok,
                tool_count: *tool_count,
            }),
            ServerOutcome::Fault(fault) => OutcomeWire::Fault(FaultOutcome {
                status: fault.tag,
                http_status: fault.status_code,
            }),
        }
    }

    fn aggregate_server_key(&self, server: &MCPServer) -> String {
        let prefix = get_server_prefix(server, &PrefixPolicy::default());
        if prefix.is_empty() {
            "unknown".to_owned()
        } else {
            prefix
        }
    }

    fn reject_client(
        &self,
        _headers: &RawHeaders,
        _auth: &UserAPIKeyAuth,
    ) -> Result<(), RestAccessError> {
        match &self.reject {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn virtual_tool_definitions(&self) -> Vec<VirtualToolDefinition> {
        self.virtual_tools.clone()
    }
}

impl ActingPorts for FakeDeps {
    fn acting_user_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send {
        std::future::ready(Ok(auth.clone()))
    }

    fn toolset_by_name(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<ToolsetRef>, RestAccessError>> + Send {
        let found = match self.toolset.as_deref() {
            Some(toolset) if name == toolset => Ok(Some(ToolsetRef {
                toolset_id: "ts-1".to_owned(),
            })),
            Some(_) | None => Ok(None),
        };
        std::future::ready(found)
    }

    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        _toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send {
        std::future::ready(Ok(auth.clone()))
    }
}

impl AccessContexts for FakeDeps {
    fn contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, RestAccessError>> + Send {
        std::future::ready(Ok(vec![auth.clone()]))
    }

    fn allowed_servers(
        &self,
        _context: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, RestAccessError>> + Send {
        let servers = self.allowed_servers.clone();
        std::future::ready(Ok(servers))
    }
}

impl UserTokenReads for FakeDeps {
    fn stored_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        std::future::ready(Ok(None))
    }

    fn user_credentials(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError>> + Send
    {
        self.credential_calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(Vec::new()))
    }

    fn valid_token(
        &self,
        _user_id: &str,
        _server: &MCPServer,
        credential: Option<OAuthCredentialPayload>,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        std::future::ready(Ok(credential))
    }
}

struct ServeAll;

impl GuardrailHook for ServeAll {
    fn pre_call_hook(
        &self,
        _context: GuardrailCallContext<'_>,
    ) -> impl Future<Output = Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure>> + Send
    {
        std::future::ready(Ok(None))
    }
}

struct BlocksName {
    name: String,
}

impl GuardrailHook for BlocksName {
    fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> impl Future<Output = Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure>> + Send
    {
        let outcome = if context.tool_name == self.name.as_str() {
            Err(blocked())
        } else {
            Ok(None)
        };
        std::future::ready(outcome)
    }
}

struct BlocksDescription {
    text: String,
}

impl GuardrailHook for BlocksDescription {
    fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> impl Future<Output = Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure>> + Send
    {
        let outcome = if context.description == self.text.as_str() {
            Err(blocked())
        } else {
            Ok(None)
        };
        std::future::ready(outcome)
    }
}

fn blocked() -> GuardrailFailure {
    GuardrailFailure {
        exception_type: "Blocked".to_owned(),
        exception_message: "blocked".to_owned(),
        detail_error: None,
    }
}

fn deps() -> FakeDeps {
    FakeDeps {
        outcomes: BTreeMap::new(),
        virtual_tools: Vec::new(),
        reject: None,
        allowed_servers: Vec::new(),
        permission_failure: None,
        toolset: None,
        filter_calls: AtomicUsize::new(0),
        credential_calls: AtomicUsize::new(0),
        cleared_fetches: AtomicUsize::new(0),
        guardrail_fetches: AtomicUsize::new(0),
        shared_auth: AtomicUsize::new(0),
        per_server_auth: AtomicUsize::new(0),
    }
}

fn allow(mut ports: FakeDeps, ids: &[&str]) -> FakeDeps {
    ports.allowed_servers = ids.iter().map(|id| (*id).to_owned()).collect();
    ports
}

fn with_tools(mut ports: FakeDeps, server_id: &str, tools: Vec<MCPTool>) -> FakeDeps {
    ports
        .outcomes
        .insert(server_id.to_owned(), FakeOutcome::Tools(tools));
    ports
}

fn with_fault(mut ports: FakeDeps, server_id: &str, fault: ListFault) -> FakeDeps {
    ports
        .outcomes
        .insert(server_id.to_owned(), FakeOutcome::Fault(fault));
    ports
}

fn with_auth_error(mut ports: FakeDeps, server_id: &str, status: u16) -> FakeDeps {
    ports.outcomes.insert(
        server_id.to_owned(),
        FakeOutcome::Auth(UpstreamAuthError {
            status_code: status,
            www_authenticate: None,
            server_name: String::new(),
        }),
    );
    ports
}

fn server(source: &str) -> MCPServer {
    serde_json::from_str(source).expect("server record")
}

fn alpha() -> MCPServer {
    server(ALPHA)
}

fn beta() -> MCPServer {
    server(BETA)
}

fn restricted() -> MCPServer {
    server(RESTRICTED)
}

fn oauth_v1() -> MCPServer {
    server(OAUTH_V1)
}

fn pinned_server() -> MCPServer {
    server(PINNED)
}

fn state<P, H>(ports: P, servers: Vec<MCPServer>, hook: H) -> ToolListState<P, H> {
    ToolListState {
        ports: Arc::new(ports),
        hook: Arc::new(hook),
        registry: Arc::new(RwLock::new(ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: false,
                internal_ip_ranges: None,
            },
            servers,
            Vec::new(),
        ))),
        network: TrustedNetworkSettings::default(),
        server_prefix: PrefixPolicy::default(),
        catalog_prefix: CatalogPrefixPolicy::default(),
        scan: ScanSettings::default(),
    }
}

fn auth(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).expect("auth fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("auth record")
}

fn plain_auth() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"u1"}"#)
}

fn admin_auth() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"admin","user_role":"proxy_admin"}"#)
}

fn search_auth() -> UserAPIKeyAuth {
    auth(
        r#"{"user_id":"u2","object_permission":{"object_permission_id":"p1","mcp_servers":["s1"],"mcp_tool_search_enabled":true}}"#,
    )
}

fn admin_search_auth() -> UserAPIKeyAuth {
    auth(
        r#"{"user_id":"admin","user_role":"proxy_admin","object_permission":{"object_permission_id":"p1","mcp_servers":["s1"],"mcp_tool_search_enabled":true}}"#,
    )
}

fn request(query: Option<&str>) -> ToolListRequest<'_> {
    request_with(query, &[], None)
}

fn request_with<'request>(
    query: Option<&'request str>,
    headers: &'request [(&'request [u8], &'request [u8])],
    peer: Option<&'request str>,
) -> ToolListRequest<'request> {
    ToolListRequest {
        query,
        header_pairs: headers,
        peer,
        base_url: None,
        request_path: "/mcp-rest/tools/list",
        original_path: None,
    }
}

fn tool(name: &str) -> MCPTool {
    MCPTool {
        name: name.to_owned(),
        description: Some(format!("{name} tool")),
        title: None,
        input_schema: schema(),
        output_schema: None,
        execution: None,
        annotations: None,
        icons: None,
        meta: None,
    }
}

fn schema() -> BTreeMap<String, JsonValue> {
    serde_json::from_str(r#"{"type":"object"}"#).expect("schema")
}

fn virtual_tool(name: &str) -> VirtualToolDefinition {
    VirtualToolDefinition {
        name: name.to_owned(),
        description: "virtual".to_owned(),
        input_schema: schema(),
    }
}

#[derive(Deserialize)]
struct ListView {
    tools: Vec<ToolView>,
    error: Option<String>,
    message: String,
}

#[derive(Deserialize)]
struct ToolView {
    name: String,
    title: Option<String>,
    description: Option<String>,
    #[serde(rename = "inputSchema")]
    input_schema: BTreeMap<String, JsonValue>,
    execution: Option<JsonData>,
    #[serde(rename = "outputSchema")]
    output_schema: Option<JsonData>,
    #[serde(default)]
    mcp_info: BTreeMap<String, JsonValue>,
}

#[derive(Deserialize)]
struct PinnedView {
    description: String,
    input_schema: BTreeMap<String, JsonValue>,
}

#[derive(Deserialize)]
struct AggregateView {
    tools: Vec<ToolView>,
    error: Option<String>,
    message: String,
    server_outcomes: BTreeMap<String, OutcomeView>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OutcomeView {
    Ok {
        status: String,
        tool_count: usize,
    },
    Fault {
        status: String,
        http_status: Option<u16>,
    },
}

#[derive(Deserialize)]
struct DetailView {
    detail: JsonData,
}

#[derive(Deserialize)]
struct FlagDetailView {
    detail: Vec<FlagView>,
}

#[derive(Deserialize)]
struct FlagView {
    loc: Vec<String>,
    msg: String,
    #[serde(rename = "type")]
    issue_type: String,
}

fn decode<T: DeserializeOwned>(reply: &ToolListReply) -> T {
    serde_json::from_str(&reply.body).expect("response body")
}

fn pinned_view(pinned: &PinnedMCPTool) -> PinnedView {
    let text = serde_json::to_string(pinned).expect("pinned entry json");
    serde_json::from_str(&text).expect("pinned entry view")
}

fn names(tools: &[ToolView]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

fn error_detail(detail: &JsonData) -> (String, String) {
    match detail {
        JsonData::Object(fields) => (
            string_field(fields, "error"),
            string_field(fields, "message"),
        ),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => panic!("detail is not an error object"),
    }
}

fn string_field(fields: &BTreeMap<String, JsonData>, name: &str) -> String {
    match fields.get(name) {
        Some(JsonData::String(value)) => value.clone(),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => panic!("{name} is not a string"),
    }
}

fn detail_text(detail: &JsonData) -> String {
    match detail {
        JsonData::String(value) => value.clone(),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => panic!("detail is not text"),
    }
}

fn ok_count(outcomes: &BTreeMap<String, OutcomeView>, key: &str) -> usize {
    match outcomes.get(key) {
        Some(OutcomeView::Ok { status, tool_count }) => {
            assert_eq!(status, "ok");
            *tool_count
        }
        Some(OutcomeView::Fault { .. }) | None => panic!("expected an ok outcome for {key}"),
    }
}

fn fault_status(outcomes: &BTreeMap<String, OutcomeView>, key: &str) -> (String, Option<u16>) {
    match outcomes.get(key) {
        Some(OutcomeView::Fault {
            status,
            http_status,
        }) => (status.clone(), *http_status),
        Some(OutcomeView::Ok { .. }) | None => panic!("expected a fault outcome for {key}"),
    }
}
