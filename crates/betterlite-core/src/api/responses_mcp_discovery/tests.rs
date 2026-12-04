#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "these behavior tests exercise the production discovery service"
)]

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::PermissionList;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;

use super::McpToolListing;
use super::error::ResponsesMcpDiscoveryError;
use super::records::{DiscoveryRequest, DiscoverySettings, ResponsesMcpDiscoveryInput};
use super::service::ResponsesMcpDiscovery;
use super::{AllowedServersRequest, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest};

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;
use crate::api::responses_mcp_selection::ports::{McpServerRegistry, ToolsetPermissionSource};
use crate::api::responses_mcp_selection::records::{
    McpPermissionContext, SelectionSettings, TOOLSET_SCOPE_ID,
};
use crate::api::responses_mcp_selection::tools::McpToolConfig;

mod guardrails;
mod shapes;

type Discovery = ResponsesMcpDiscovery<FakeListing, FakePermissions, FakeRegistry>;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn json_tags(values: &[&str]) -> Vec<Json> {
    values
        .iter()
        .map(|value| Json::Text((*value).to_owned()))
        .collect()
}

fn settings() -> DiscoverySettings {
    DiscoverySettings {
        header_name: "x-mcp-auth".to_owned(),
        tags: SelectionSettings::default(),
    }
}

fn fetched(name: &str) -> McpTool {
    McpTool {
        name: name.to_owned(),
        description: None,
        input_schema: None,
        extra: Object::new(),
    }
}

fn fetched_described(name: &str, description: &str) -> McpTool {
    McpTool {
        description: Some(description.to_owned()),
        ..fetched(name)
    }
}

fn mcp_tool(server_url: &str) -> McpToolConfig {
    McpToolConfig {
        kind: Some("mcp".to_owned()),
        server_url: Some(server_url.to_owned()),
        allowed_tools: None,
        authorization: None,
        headers: None,
        extra: Object::new(),
    }
}

fn gateway_tool(name: &str) -> McpToolConfig {
    mcp_tool(&format!("litellm_proxy/mcp/{name}"))
}

#[derive(Clone, Copy)]
enum ServerKind {
    Weather,
    Zapier,
}

fn server(kind: ServerKind) -> MCPServer {
    let source = match kind {
        ServerKind::Weather => {
            r#"{"server_id":"id-weather","name":"Weather","server_name":"weather","transport":"http"}"#
        }
        ServerKind::Zapier => {
            r#"{"server_id":"id-zapier","name":"Zapier","alias":"zapier","transport":"http"}"#
        }
    };
    serde_json::from_str(source).unwrap()
}

fn team_server() -> MCPServer {
    serde_json::from_str(
        r#"{"server_id":"id-team","name":"TeamTools","alias":"team","transport":"http"}"#,
    )
    .unwrap()
}

fn unknown_server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"id-unknown","name":"unknown-srv","transport":"http"}"#)
        .unwrap()
}

struct FakeRegistry {
    servers: Vec<MCPServer>,
    reads: Mutex<usize>,
}

impl FakeRegistry {
    fn new(servers: Vec<MCPServer>) -> Self {
        Self {
            servers,
            reads: Mutex::new(0),
        }
    }
}

impl McpServerRegistry for FakeRegistry {
    fn registered_servers(&self) -> Vec<MCPServer> {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        let next = reads.saturating_add(1);
        *reads = next;
        drop(reads);
        self.servers.clone()
    }
}

enum ScriptedPermissions {
    Allowing(BTreeMap<String, Vec<String>>),
    Failing(String),
}

struct FakePermissions {
    scripted: ScriptedPermissions,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakePermissions {
    fn allowing(permissions: BTreeMap<String, Vec<String>>) -> Self {
        Self {
            scripted: ScriptedPermissions::Allowing(permissions),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            scripted: ScriptedPermissions::Failing(message.to_owned()),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct ScriptError {
    message: String,
}

#[async_trait]
impl ToolsetPermissionSource for FakePermissions {
    type Error = ScriptError;

    async fn resolve_toolset_permissions(
        &self,
        toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptError> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(toolset_ids.to_vec());
        drop(calls);
        match &self.scripted {
            ScriptedPermissions::Allowing(permissions) => Ok(permissions.clone()),
            ScriptedPermissions::Failing(message) => Err(ScriptError {
                message: message.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListingCall {
    auth: Option<String>,
    permissions: Option<McpPermissionContext>,
    servers: Option<Vec<String>>,
    auth_header: Option<String>,
    server_auth_headers: Option<BTreeMap<String, BTreeMap<String, String>>>,
    raw_headers: Option<BTreeMap<String, String>>,
    trace: Option<String>,
    tags: Vec<Json>,
    spendlogs: bool,
    source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowedCall {
    auth: Option<String>,
    permissions: Option<McpPermissionContext>,
    servers: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LookupCall {
    auth: Option<String>,
    name: String,
}

struct FakeListing {
    database: bool,
    tools: Vec<McpTool>,
    listing_error: Option<String>,
    allowed: Vec<MCPServer>,
    allowed_error: Option<String>,
    toolsets: BTreeMap<String, ToolsetLookup>,
    toolset_errors: BTreeMap<String, String>,
    listing_calls: Mutex<Vec<ListingCall>>,
    allowed_calls: Mutex<Vec<AllowedCall>>,
    lookup_calls: Mutex<Vec<LookupCall>>,
}

impl FakeListing {
    fn new(database: bool) -> Self {
        Self {
            database,
            tools: Vec::new(),
            listing_error: None,
            allowed: Vec::new(),
            allowed_error: None,
            toolsets: BTreeMap::new(),
            toolset_errors: BTreeMap::new(),
            listing_calls: Mutex::new(Vec::new()),
            allowed_calls: Mutex::new(Vec::new()),
            lookup_calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    fn returning(mut self, tools: Vec<McpTool>) -> Self {
        self.tools = tools;
        self
    }

    #[must_use]
    fn failing(mut self, message: &str) -> Self {
        self.listing_error = Some(message.to_owned());
        self
    }

    #[must_use]
    fn allowing(mut self, servers: Vec<MCPServer>) -> Self {
        self.allowed = servers;
        self
    }

    #[must_use]
    fn failing_allowed(mut self, message: &str) -> Self {
        self.allowed_error = Some(message.to_owned());
        self
    }

    #[must_use]
    fn serving(mut self, name: &str, toolset_id: &str) -> Self {
        self.toolsets.insert(
            name.to_owned(),
            ToolsetLookup::Found {
                toolset_id: toolset_id.to_owned(),
            },
        );
        self
    }

    #[must_use]
    fn denying(mut self, name: &str) -> Self {
        self.toolsets.insert(name.to_owned(), ToolsetLookup::Denied);
        self
    }

    #[must_use]
    fn failing_lookup(mut self, name: &str, message: &str) -> Self {
        self.toolset_errors
            .insert(name.to_owned(), message.to_owned());
        self
    }

    fn record_allowed(&self, request: &AllowedServersRequest<'_, String>) {
        push_call(
            &self.allowed_calls,
            AllowedCall {
                auth: request.auth.cloned(),
                permissions: request.permissions.cloned(),
                servers: request.servers.map(<[String]>::to_vec),
            },
        );
    }
}

fn exposed(
    headers: &BTreeMap<String, BTreeMap<String, SecretString>>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    headers
        .iter()
        .map(|(alias, entries)| {
            let values = entries
                .iter()
                .map(|(name, secret)| (name.clone(), secret.expose_secret().to_owned()))
                .collect();
            (alias.clone(), values)
        })
        .collect()
}

fn push_call<T>(calls: &Mutex<Vec<T>>, call: T) {
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(call);
}

fn scripted_result<T>(error: &Option<String>, values: &[T]) -> Result<Vec<T>, ScriptError>
where
    T: Clone,
{
    match error {
        Some(message) => Err(ScriptError {
            message: message.clone(),
        }),
        None => Ok(values.to_vec()),
    }
}

#[async_trait]
impl McpToolListing for FakeListing {
    type Auth = String;
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        self.database
    }

    async fn list_tools(
        &self,
        request: &ToolListingRequest<'_, String>,
    ) -> Result<Vec<McpTool>, ScriptError> {
        let call = ListingCall {
            auth: request.auth.cloned(),
            permissions: request.permissions.cloned(),
            servers: request.servers.map(<[String]>::to_vec),
            auth_header: request
                .mcp_auth_header
                .map(|secret| secret.expose_secret().to_owned()),
            server_auth_headers: request.mcp_server_auth_headers.map(exposed),
            raw_headers: request.raw_headers.cloned(),
            trace: request.litellm_trace_id.map(str::to_owned),
            tags: request.request_tags.to_vec(),
            spendlogs: request.log_list_tools_to_spendlogs,
            source: request.list_tools_log_source.to_owned(),
        };
        push_call(&self.listing_calls, call);
        scripted_result(&self.listing_error, &self.tools)
    }

    async fn allowed_servers(
        &self,
        request: &AllowedServersRequest<'_, String>,
    ) -> Result<Vec<MCPServer>, ScriptError> {
        self.record_allowed(request);
        if let Some(message) = &self.allowed_error {
            return Err(ScriptError {
                message: message.clone(),
            });
        }
        Ok(self.allowed.clone())
    }

    async fn lookup_toolset(
        &self,
        request: &ToolsetLookupRequest<'_, String>,
    ) -> Result<ToolsetLookup, ScriptError> {
        self.lookup_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(LookupCall {
                auth: request.auth.cloned(),
                name: request.name.to_owned(),
            });
        if let Some(message) = self.toolset_errors.get(request.name) {
            return Err(ScriptError {
                message: message.clone(),
            });
        }
        Ok(self
            .toolsets
            .get(request.name)
            .cloned()
            .unwrap_or(ToolsetLookup::Missing))
    }
}

fn discovery(
    listing: FakeListing,
    permissions: FakePermissions,
    registry: FakeRegistry,
) -> Discovery {
    ResponsesMcpDiscovery::new(
        listing,
        permissions,
        registry,
        settings(),
        ApiLimits::default(),
    )
}

fn request_json(source: &str) -> DiscoveryRequest<String> {
    serde_json::from_str(source).unwrap()
}

fn discover_input(
    request: &str,
    tools: Vec<McpToolConfig>,
    gateway_tools: Vec<McpToolConfig>,
    permission_context: Option<McpPermissionContext>,
) -> ResponsesMcpDiscoveryInput<String> {
    ResponsesMcpDiscoveryInput {
        request: request_json(request),
        tools,
        gateway_tools,
        permission_context,
    }
}

fn reads(registry: &FakeRegistry) -> usize {
    *registry
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn listing_calls(listing: &FakeListing) -> Vec<ListingCall> {
    listing
        .listing_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn allowed_calls(listing: &FakeListing) -> Vec<AllowedCall> {
    listing
        .allowed_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn lookup_calls(listing: &FakeListing) -> Vec<LookupCall> {
    listing
        .lookup_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn permission_calls(permissions: &FakePermissions) -> Vec<Vec<String>> {
    permissions
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn tool_names(tools: &[McpTool]) -> Vec<String> {
    tools.iter().map(|tool| tool.name.clone()).collect()
}

#[tokio::test]
async fn authorized_server_tools() {
    let permissions: BTreeMap<String, Vec<String>> = [
        ("id-tools".to_owned(), strings(&["search"])),
        ("id-weather-server".to_owned(), strings(&["forecast"])),
    ]
    .into_iter()
    .collect();
    let service = discovery(
        FakeListing::new(true)
            .returning(vec![
                fetched("team-tools-search"),
                fetched_described("weather-forecast", "daily forecast"),
                fetched("weather-forecast"),
                fetched("private-secret"),
                fetched(""),
            ])
            .serving("team-tools", "id-team-tools")
            .denying("private")
            .allowing(vec![
                server(ServerKind::Weather),
                team_server(),
                unknown_server(),
            ]),
        FakePermissions::allowing(permissions.clone()),
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
    );
    let weather = McpToolConfig {
        allowed_tools: Some(McpAllowedToolsValue::List(strings(&[
            "weather-forecast",
            "team-tools-search",
        ]))),
        ..gateway_tool("weather")
    };
    let input = discover_input(
        r#"{"user_api_key_auth":"key-1","litellm_trace_id":"trace-1"}"#,
        Vec::new(),
        vec![
            weather,
            gateway_tool("team-tools"),
            gateway_tool("private"),
            gateway_tool("unknown"),
        ],
        None,
    );
    let result = service.discover(&input).await.unwrap();
    assert_eq!(
        tool_names(&result.tools),
        strings(&["team-tools-search", "weather-forecast"])
    );
    assert_eq!(
        result.tool_server_map,
        BTreeMap::from([
            ("team-tools-search".to_owned(), "team".to_owned()),
            ("weather-forecast".to_owned(), "weather".to_owned()),
        ])
    );
    assert_eq!(
        result.allowed_server_names,
        strings(&["weather", "team", "unknown-srv"])
    );
    assert!(result.permissions_applied);
    let context = result.permission_context.as_ref().unwrap();
    assert!(context.explicit_grants_only);
    let row = context.object_permission.as_ref().unwrap();
    assert_eq!(row.object_permission_id, TOOLSET_SCOPE_ID);
    assert_eq!(
        row.mcp_servers,
        PermissionList(Some(strings(&[
            "id-tools",
            "id-weather-server",
            "unknown",
            "weather",
        ])))
    );
    assert_eq!(row.mcp_tool_permissions.as_ref(), Some(&permissions));
    assert_eq!(row.mcp_toolsets, None);
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].level, DiagnosticLevel::Debug.as_str());
    assert_eq!(
        result.diagnostics[0].message,
        "Key does not have access to toolset 'private', skipping."
    );
    assert_eq!(
        lookup_calls(&service.listing)
            .into_iter()
            .map(|call| call.name)
            .collect::<Vec<String>>(),
        strings(&["team-tools", "private", "unknown"])
    );
    assert_eq!(
        permission_calls(&service.permissions),
        vec![strings(&["id-team-tools"])]
    );
    assert_eq!(reads(&service.registry), 1);
    let allowed = allowed_calls(&service.listing);
    assert_eq!(allowed.len(), 1);
    assert_eq!(allowed[0].auth, Some("key-1".to_owned()));
    assert_eq!(allowed[0].servers, None);
    assert_eq!(allowed[0].permissions.as_ref(), Some(context));
    let calls = listing_calls(&service.listing);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].servers, None);
    assert_eq!(calls[0].auth, Some("key-1".to_owned()));
    assert_eq!(calls[0].permissions.as_ref(), Some(context));
    assert_eq!(calls[0].trace, Some("trace-1".to_owned()));
    assert!(calls[0].spendlogs);
    assert_eq!(calls[0].source, "responses");
}

#[tokio::test]
async fn a_missing_database_appends_every_gateway_name() {
    let service = discovery(
        FakeListing::new(false)
            .returning(vec![fetched("solo-tool")])
            .allowing(vec![server(ServerKind::Weather)]),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
    );
    let input = discover_input(
        r#"{"user_api_key_auth":"key-1"}"#,
        Vec::new(),
        vec![gateway_tool("weather"), gateway_tool("team-tools")],
        None,
    );
    let result = service.discover(&input).await.unwrap();
    assert_eq!(tool_names(&result.tools), strings(&["solo-tool"]));
    assert_eq!(
        result.tool_server_map,
        BTreeMap::from([("solo-tool".to_owned(), "weather".to_owned())])
    );
    assert!(!result.permissions_applied);
    assert_eq!(result.permission_context, None);
    assert!(result.diagnostics.is_empty());
    assert!(lookup_calls(&service.listing).is_empty());
    assert!(permission_calls(&service.permissions).is_empty());
    let servers = Some(strings(&["weather", "team-tools"]));
    assert_eq!(listing_calls(&service.listing)[0].servers, servers);
    assert_eq!(allowed_calls(&service.listing)[0].servers, servers);
}

#[tokio::test]
async fn toolset_permission_failure_keeps_the_context() {
    let original = McpPermissionContext {
        object_permission: None,
        explicit_grants_only: false,
    };
    let service = discovery(
        FakeListing::new(true).serving("team-tools", "id-team-tools"),
        FakePermissions::failing("lookup broke"),
        FakeRegistry::new(Vec::new()),
    );
    let input = discover_input(
        r#"{"user_api_key_auth":"key-1"}"#,
        Vec::new(),
        vec![gateway_tool("team-tools")],
        Some(original.clone()),
    );
    let result = service.discover(&input).await.unwrap();
    assert!(!result.permissions_applied);
    assert_eq!(result.permission_context, Some(original));
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(
        result.diagnostics[0].message,
        "Could not apply toolset permissions: lookup broke"
    );
    assert_eq!(
        listing_calls(&service.listing)[0].permissions.as_ref(),
        result.permission_context.as_ref()
    );
}

#[tokio::test]
async fn a_missing_principal_skips_toolset_permissions() {
    let service = discovery(
        FakeListing::new(true).serving("team-tools", "id-team-tools"),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(Vec::new()),
    );
    let input = discover_input("{}", Vec::new(), vec![gateway_tool("team-tools")], None);
    let result = service.discover(&input).await.unwrap();
    assert!(!result.permissions_applied);
    assert_eq!(result.permission_context, None);
    assert!(permission_calls(&service.permissions).is_empty());
    assert_eq!(listing_calls(&service.listing)[0].auth, None);
    assert_eq!(listing_calls(&service.listing)[0].permissions, None);
}

#[tokio::test]
async fn forwarded_mcp_headers() {
    let tool: McpToolConfig = serde_json::from_str(
        r#"{"type":"mcp","server_url":"litellm_proxy/mcp/zapier","headers":{"x-mcp-zapier-authorization":"Bearer tool"}}"#,
    )
    .unwrap();
    let service = discovery(
        FakeListing::new(true)
            .returning(vec![fetched("zapier-action")])
            .allowing(vec![server(ServerKind::Zapier)]),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(vec![server(ServerKind::Zapier)]),
    );
    let input = discover_input(
        r#"{
            "secret_fields": {"raw_headers": {
                "x-mcp-auth": "auth-secret",
                "x-mcp-zapier-authorization": "Bearer raw",
                "authorization": "Bearer oauth",
                "x-mcp-servers": "a,b"
            }},
            "user_api_key_auth": "key-9",
            "metadata": {"tags": ["team-a"]},
            "litellm_trace_id": "trace-9",
            "litellm_call_id": "call-9"
        }"#,
        vec![tool],
        vec![gateway_tool("zapier")],
        None,
    );
    let result = service.discover(&input).await.unwrap();
    let context = &result.context;
    assert_eq!(
        context
            .headers
            .auth_header
            .as_ref()
            .map(|secret| secret.expose_secret()),
        Some("auth-secret")
    );
    let oauth2 = context.headers.oauth2_headers.as_ref().unwrap();
    assert_eq!(
        oauth2
            .get("Authorization")
            .map(|secret| secret.expose_secret()),
        Some("Bearer oauth")
    );
    assert_eq!(context.litellm_call_id, Some("call-9".to_owned()));
    assert_eq!(context.request_tags, json_tags(&["team-a"]));
    let rendered = format!("{context:?}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
    assert!(!rendered.contains("auth-secret"), "{rendered}");
    assert!(!rendered.contains("Bearer raw"), "{rendered}");
    assert!(!rendered.contains("Bearer oauth"), "{rendered}");
    assert!(!rendered.contains("Bearer tool"), "{rendered}");
    let calls = listing_calls(&service.listing);
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.auth.as_deref(), Some("key-9"));
    assert_eq!(call.permissions, None);
    assert_eq!(call.auth_header.as_deref(), Some("auth-secret"));
    assert_eq!(
        call.server_auth_headers,
        Some(serde_json::from_str(r#"{"zapier":{"Authorization":"Bearer tool"}}"#).unwrap())
    );
    assert_eq!(
        call.raw_headers,
        Some(
            serde_json::from_str(
                r#"{"x-mcp-auth":"auth-secret","x-mcp-zapier-authorization":"Bearer tool","authorization":"Bearer oauth","x-mcp-servers":"a,b"}"#
            )
            .unwrap()
        )
    );
    assert_eq!(call.tags, json_tags(&["team-a"]));
    assert_eq!(call.trace.as_deref(), Some("trace-9"));
    assert!(call.spendlogs);
    assert_eq!(call.source, "responses");
    assert_eq!(call.servers, Some(strings(&["zapier"])));
}

#[test]
fn listing_request_debug_redacts_raw_headers() {
    let raw_headers = BTreeMap::from([
        ("authorization".to_owned(), "Bearer oauth".to_owned()),
        ("x-mcp-auth".to_owned(), "auth-secret".to_owned()),
    ]);
    let request = ToolListingRequest {
        auth: None::<&String>,
        permissions: None,
        servers: None,
        mcp_auth_header: None,
        mcp_server_auth_headers: None,
        raw_headers: Some(&raw_headers),
        litellm_trace_id: None,
        request_tags: &[],
        log_list_tools_to_spendlogs: false,
        list_tools_log_source: "responses",
    };
    let rendered = format!("{request:?}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
    assert!(!rendered.contains("auth-secret"), "{rendered}");
    assert!(!rendered.contains("Bearer oauth"), "{rendered}");
}

#[derive(Clone, Copy)]
enum AuthSource {
    TopLevel,
    LitellmMetadata,
    Metadata,
    Absent,
}

fn context_request(source: AuthSource) -> &'static str {
    match source {
        AuthSource::TopLevel => {
            r#"{"user_api_key_auth":"top","metadata":{"user_api_key_auth":"meta"},"litellm_metadata":{"user_api_key_auth":"lite"}}"#
        }
        AuthSource::LitellmMetadata => {
            r#"{"metadata":{"user_api_key_auth":"meta"},"litellm_metadata":{"user_api_key_auth":"lite"}}"#
        }
        AuthSource::Metadata => r#"{"metadata":{"user_api_key_auth":"meta"}}"#,
        AuthSource::Absent => "{}",
    }
}

fn expected_auth(source: AuthSource) -> Option<&'static str> {
    match source {
        AuthSource::TopLevel => Some("top"),
        AuthSource::LitellmMetadata => Some("lite"),
        AuthSource::Metadata => Some("meta"),
        AuthSource::Absent => None,
    }
}

#[rstest]
#[case::top_level(AuthSource::TopLevel)]
#[case::litellm_metadata(AuthSource::LitellmMetadata)]
#[case::metadata(AuthSource::Metadata)]
#[case::absent(AuthSource::Absent)]
#[tokio::test]
async fn request_context_restored(#[case] source: AuthSource) {
    let service = discovery(
        FakeListing::new(true),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(Vec::new()),
    );
    let input = discover_input(context_request(source), Vec::new(), Vec::new(), None);
    let result = service.discover(&input).await.unwrap();
    assert_eq!(
        result.context.user_api_key_auth.as_deref(),
        expected_auth(source)
    );
    assert!(result.tools.is_empty());
    assert!(result.diagnostics.is_empty());
    assert!(!result.permissions_applied);
    assert!(listing_calls(&service.listing).is_empty());
    assert!(allowed_calls(&service.listing).is_empty());
    assert!(lookup_calls(&service.listing).is_empty());
    assert_eq!(reads(&service.registry), 0);
}

#[tokio::test]
async fn empty_gateway_tools_skip_the_manager() {
    let tool: McpToolConfig = serde_json::from_str(
        r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","headers":{"x-mcp-weather-authorization":"Bearer x"}}"#,
    )
    .unwrap();
    let original = McpPermissionContext {
        object_permission: None,
        explicit_grants_only: true,
    };
    let service = discovery(
        FakeListing::new(true),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(Vec::new()),
    );
    let input = discover_input(
        r#"{"user_api_key_auth":"key-1","litellm_trace_id":"trace-1"}"#,
        vec![tool],
        Vec::new(),
        Some(original.clone()),
    );
    let result = service.discover(&input).await.unwrap();
    assert!(result.tools.is_empty());
    assert!(result.tool_server_map.is_empty());
    assert!(result.allowed_server_names.is_empty());
    assert_eq!(result.permission_context, Some(original));
    assert!(!result.permissions_applied);
    assert!(result.diagnostics.is_empty());
    assert_eq!(
        result
            .context
            .headers
            .server_auth_headers
            .as_ref()
            .and_then(|servers| servers.get("weather"))
            .and_then(|entries| entries.get("Authorization"))
            .map(|secret| secret.expose_secret()),
        Some("Bearer x")
    );
    assert!(listing_calls(&service.listing).is_empty());
    assert!(allowed_calls(&service.listing).is_empty());
    assert!(lookup_calls(&service.listing).is_empty());
    assert_eq!(reads(&service.registry), 0);
}

#[derive(Clone, Copy)]
enum FailureCase {
    Listing,
    Allowed,
    Lookup,
}

fn failing_service(case: FailureCase) -> Discovery {
    let base = FakeListing::new(true)
        .returning(vec![fetched("weather-ok")])
        .allowing(vec![server(ServerKind::Weather)]);
    let listing = match case {
        FailureCase::Listing => base.failing("listing down"),
        FailureCase::Allowed => base.failing_allowed("allowed down"),
        FailureCase::Lookup => base.failing_lookup("team-tools", "lookup down"),
    };
    discovery(
        listing,
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
    )
}

fn failing_input(case: FailureCase) -> ResponsesMcpDiscoveryInput<String> {
    let gateway = match case {
        FailureCase::Lookup => gateway_tool("team-tools"),
        FailureCase::Listing | FailureCase::Allowed => gateway_tool("weather"),
    };
    discover_input("{}", Vec::new(), vec![gateway], None)
}

#[rstest]
#[case::listing(FailureCase::Listing)]
#[case::allowed(FailureCase::Allowed)]
#[case::lookup(FailureCase::Lookup)]
#[tokio::test]
async fn tool_discovery_error(#[case] case: FailureCase) {
    let service = failing_service(case);
    let input = failing_input(case);
    match case {
        FailureCase::Listing => {
            let error = service.discover(&input).await.unwrap_err();
            let ResponsesMcpDiscoveryError::Listing(source) = error else {
                panic!("expected a listing error");
            };
            assert_eq!(source.to_string(), "listing down");
            assert!(allowed_calls(&service.listing).is_empty());
        }
        FailureCase::Allowed => {
            let error = service.discover(&input).await.unwrap_err();
            let ResponsesMcpDiscoveryError::AllowedServers(source) = error else {
                panic!("expected an allowed servers error");
            };
            assert_eq!(source.to_string(), "allowed down");
            assert_eq!(listing_calls(&service.listing).len(), 1);
        }
        FailureCase::Lookup => {
            let result = service.discover(&input).await.unwrap();
            assert_eq!(tool_names(&result.tools), strings(&["weather-ok"]));
            assert_eq!(result.diagnostics.len(), 1);
            assert_eq!(
                result.diagnostics[0].message,
                "Could not resolve 'team-tools' as toolset: lookup down"
            );
            assert_eq!(
                listing_calls(&service.listing)[0].servers,
                Some(strings(&["team-tools"]))
            );
        }
    }
}
