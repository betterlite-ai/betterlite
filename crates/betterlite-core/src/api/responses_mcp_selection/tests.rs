#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_db::budget_permission_rows::{LiteLLMObjectPermissionTable, PermissionList};
use betterlite_logging::logging_metadata::tags::TagError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::sdk::tools::McpToolFilter;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

use super::ports::{McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource};
use super::records::{
    McpPermissionContext, ParentRequest, ResponsesMcpSelectionInput, ResponsesMcpSelectionResult,
    SelectionSettings,
};
use super::selection::ResponsesMcpSelection;
use super::served::{registry_serves as serves, served_names};
use super::tags::parent_request_tags as compute_tags;
use super::tools::{McpToolConfig, proxy_path_mcp_name};

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

mod limits;

type Selection = ResponsesMcpSelection<FakeRegistry, FakeCatalog, FakePermissions>;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn json_tags(values: &[&str]) -> Vec<Json> {
    values
        .iter()
        .map(|value| Json::Text((*value).to_owned()))
        .collect()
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

fn function_tool() -> McpToolConfig {
    McpToolConfig {
        kind: Some("function".to_owned()),
        server_url: Some("litellm_proxy".to_owned()),
        allowed_tools: None,
        authorization: None,
        headers: None,
        extra: Object::new(),
    }
}

#[derive(Clone, Copy)]
enum ServerKind {
    Weather,
    Zapier,
}

fn server(kind: ServerKind) -> MCPServer {
    let source = match kind {
        ServerKind::Weather => {
            r#"{"server_id":"id-weather","name":"Weather","server_name":"weather-srv","transport":"http"}"#
        }
        ServerKind::Zapier => {
            r#"{"server_id":"id-zapier","name":"Zapier","alias":"zapier","server_name":"zapier-srv","transport":"http","access_groups":["team-a"],"short_prefix":"Wx9"}"#
        }
    };
    serde_json::from_str(source).unwrap()
}

fn policy() -> PrefixPolicy {
    PrefixPolicy {
        separator: "-".to_owned(),
        short_prefix_enabled: false,
    }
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

struct FakeCatalog {
    database: bool,
    found: Vec<String>,
    errors: BTreeMap<String, String>,
    lookups: Mutex<Vec<String>>,
}

impl FakeCatalog {
    fn new(database: bool) -> Self {
        Self {
            database,
            found: Vec::new(),
            errors: BTreeMap::new(),
            lookups: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    fn failing(mut self, name: &str, message: &str) -> Self {
        self.errors.insert(name.to_owned(), message.to_owned());
        self
    }

    #[must_use]
    fn serving(mut self, name: &str) -> Self {
        self.found.push(name.to_owned());
        self
    }
}

fn toolset(name: &str) -> MCPToolset {
    MCPToolset {
        toolset_id: format!("id-{name}"),
        toolset_name: name.to_owned(),
        description: None,
        tools: Vec::new(),
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

#[async_trait]
impl ToolsetCatalog for FakeCatalog {
    type Error = ScriptError;

    fn has_database(&self) -> bool {
        self.database
    }

    async fn toolset_by_name_cached(&self, name: &str) -> Result<Option<MCPToolset>, ScriptError> {
        let mut lookups = self.lookups.lock().unwrap_or_else(PoisonError::into_inner);
        lookups.push(name.to_owned());
        drop(lookups);
        if let Some(message) = self.errors.get(name) {
            return Err(ScriptError {
                message: message.clone(),
            });
        }
        if self.found.iter().any(|found| found == name) {
            return Ok(Some(toolset(name)));
        }
        Ok(None)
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

fn selection(
    registry: FakeRegistry,
    catalog: FakeCatalog,
    permissions: FakePermissions,
) -> Selection {
    Selection {
        registry,
        toolsets: catalog,
        permissions,
        settings: SelectionSettings::default(),
        limits: ApiLimits::default(),
    }
}

fn reads(registry: &FakeRegistry) -> usize {
    *registry
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn lookups(catalog: &FakeCatalog) -> Vec<String> {
    catalog
        .lookups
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

#[rstest]
#[case::alias("https://gw.example.com/mcp/zapier")]
#[case::uppercase_alias("https://gw.example.com/mcp/ZAPIER")]
#[case::server_name("https://gw.example.com/mcp/zapier-srv")]
#[case::access_group("https://gw.example.com/mcp/team-a")]
#[case::short_prefix("https://gw.example.com/mcp/Wx9")]
#[case::lower_short_prefix("https://gw.example.com/mcp/wx9")]
#[case::name("https://gw.example.com/mcp/Zapier")]
#[tokio::test]
async fn registered_gateway_url(#[case] server_url: &str) {
    let service = selection(
        FakeRegistry::new(vec![server(ServerKind::Zapier)]),
        FakeCatalog::new(true),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool(server_url), mcp_tool("litellm_proxy")],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    let name = server_url.rsplit_once("/mcp/").unwrap().1;
    let rewritten = format!("litellm_proxy/mcp/{name}");
    assert_eq!(result.served, vec![name.to_owned()]);
    assert_eq!(result.routes, vec![true, true]);
    assert!(result.should_use_gateway);
    assert_eq!(result.split.gateway_tools.len(), 2);
    assert_eq!(
        result.split.gateway_tools[0].server_url.as_deref(),
        Some(rewritten.as_str())
    );
    assert!(result.split.other_tools.is_empty());
    assert_eq!(reads(&service.registry), 1);
    assert_eq!(lookups(&service.toolsets), Vec::<String>::new());
}

#[rstest]
#[case::alias("zapier", true)]
#[case::uppercase_alias("ZAPIER", true)]
#[case::server_name("zapier-srv", true)]
#[case::server_id("id-zapier", true)]
#[case::short_prefix("Wx9", true)]
#[case::lower_short_prefix("wx9", true)]
#[case::display_name("Zapier", true)]
#[case::display_name_only("Weather", true)]
#[case::access_group("team-a", true)]
#[case::access_group_case_sensitive("TEAM-A", false)]
#[case::unknown("zapier-extra", false)]
#[test]
fn registry_serves_names(#[case] name: &str, #[case] expected: bool) {
    let servers = vec![server(ServerKind::Zapier), server(ServerKind::Weather)];
    assert_eq!(serves(name, &servers, &policy()), expected);
}

#[rstest]
#[case::proxy_path("https://gw.example.com/mcp/weather", Some("weather"))]
#[case::localhost("http://localhost:4000/mcp/zapier", Some("zapier"))]
#[case::last_segment("https://gw/mcp/x/mcp/y", Some("y"))]
#[case::query("https://gw/mcp/x?y=1", Some("x?y=1"))]
#[case::trailing_slash("https://gw/mcp/weather/", None)]
#[case::empty_name("https://gw/mcp/", None)]
#[case::empty_host("https:///mcp/x", None)]
#[case::nested_path("https://gw/mcp/a/b", None)]
#[case::newline_host("https://gw\n/mcp/x", None)]
#[case::other_scheme("ftp://gw/mcp/x", None)]
#[case::no_scheme("/mcp/x", None)]
#[case::gateway_name("litellm_proxy", None)]
#[test]
fn proxy_path_mcp_name_table(#[case] server_url: &str, #[case] expected: Option<&str>) {
    assert_eq!(proxy_path_mcp_name(&mcp_tool(server_url)), expected);
}

#[rstest]
#[case::no_request(None, &[])]
#[case::metadata_tags(
    Some(r#"{"metadata":{"tags":["a","b"]},"litellm_metadata":{"tags":["c"]}}"#),
    &["a", "b"]
)]
#[case::litellm_metadata_tags(Some(r#"{"litellm_metadata":{"tags":["c"]}}"#), &["c"])]
#[case::empty_metadata_tags_are_used_as_given(
    Some(r#"{"metadata":{"tags":[]},"litellm_metadata":{"tags":["c"]}}"#),
    &[]
)]
#[case::user_agent(
    Some(r#"{"proxy_server_request":{"headers":{"user-agent":"sdk/1.2"}}}"#),
    &["User-Agent: sdk", "User-Agent: sdk/1.2"]
)]
#[case::nested_params(
    Some(
        r#"{"litellm_params":{"metadata":{"tags":["p"]},"proxy_server_request":{"headers":{"user-agent":"cli"}}}}"#
    ),
    &["p", "User-Agent: cli"]
)]
#[case::extra_header(
    Some(r#"{"proxy_server_request":{"headers":{"x-team":"core"}}}"#),
    &["x-team: core"]
)]
#[test]
fn parent_request_tags(#[case] source: Option<&str>, #[case] expected: &[&str]) {
    let request = source.map(|text| serde_json::from_str::<ParentRequest>(text).unwrap());
    let settings = SelectionSettings {
        separator: "-".to_owned(),
        short_prefix_enabled: false,
        disable_user_agent_tags: false,
        extra_spend_tag_headers: strings(&["x-team"]),
    };
    assert_eq!(
        compute_tags(request.as_ref(), &settings).unwrap(),
        json_tags(expected)
    );
}

#[test]
fn user_agent_tags_can_be_disabled() {
    let request: ParentRequest =
        serde_json::from_str(r#"{"proxy_server_request":{"headers":{"user-agent":"sdk/1.2"}}}"#)
            .unwrap();
    let settings = SelectionSettings {
        separator: "-".to_owned(),
        short_prefix_enabled: false,
        disable_user_agent_tags: true,
        extra_spend_tag_headers: Vec::new(),
    };
    assert_eq!(
        compute_tags(Some(&request), &settings).unwrap(),
        Vec::<Json>::new()
    );
}

#[test]
fn empty_extra_header_value_is_used_as_given() {
    let request: ParentRequest =
        serde_json::from_str(r#"{"proxy_server_request":{"headers":{"x-team":""}}}"#).unwrap();
    let settings = SelectionSettings {
        separator: "-".to_owned(),
        short_prefix_enabled: false,
        disable_user_agent_tags: false,
        extra_spend_tag_headers: strings(&["x-team"]),
    };
    assert_eq!(
        compute_tags(Some(&request), &settings).unwrap(),
        json_tags(&["x-team: "])
    );
}

#[test]
fn a_non_list_metadata_tags_value_is_refused() {
    let request: ParentRequest = serde_json::from_str(r#"{"metadata":{"tags":"a"}}"#).unwrap();
    let error = compute_tags(Some(&request), &SelectionSettings::default()).unwrap_err();
    assert!(matches!(error, TagError::TagsType { field: "metadata" }));
}

#[test]
fn credentials_never_reach_debug() {
    let input: ResponsesMcpSelectionInput = serde_json::from_str(
        r#"{"tools":[{"type":"mcp","server_url":"litellm_proxy","authorization":"Bearer sk-tool","headers":{"x-api-key":"sk-header"}}],"parent_request":{"proxy_server_request":{"headers":{"authorization":"Bearer sk-parent"}}}}"#,
    )
    .unwrap();
    let rendered = format!("{input:?}");
    assert!(!rendered.contains("sk-tool"), "{rendered}");
    assert!(!rendered.contains("sk-header"), "{rendered}");
    assert!(!rendered.contains("sk-parent"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

#[test]
fn credentials_compare_by_their_text() {
    let one: McpToolConfig = serde_json::from_str(
        r#"{"type":"mcp","server_url":"litellm_proxy","authorization":"Bearer one"}"#,
    )
    .unwrap();
    let same: McpToolConfig = serde_json::from_str(
        r#"{"type":"mcp","server_url":"litellm_proxy","authorization":"Bearer one"}"#,
    )
    .unwrap();
    let other: McpToolConfig = serde_json::from_str(
        r#"{"type":"mcp","server_url":"litellm_proxy","authorization":"Bearer two"}"#,
    )
    .unwrap();
    assert_eq!(one, same);
    assert_ne!(one, other);
}

#[derive(Clone, Copy)]
enum CatalogCase {
    NoDatabase,
    NotFound,
    LookupError,
}

fn unknown_catalog(case: CatalogCase) -> FakeCatalog {
    match case {
        CatalogCase::NoDatabase => FakeCatalog::new(false),
        CatalogCase::NotFound => FakeCatalog::new(true),
        CatalogCase::LookupError => FakeCatalog::new(true).failing("unknown", "lookup failed"),
    }
}

#[rstest]
#[case::no_database(CatalogCase::NoDatabase, None)]
#[case::not_found(CatalogCase::NotFound, None)]
#[case::lookup_error(CatalogCase::LookupError, Some("lookup failed"))]
#[tokio::test]
async fn unknown_server_no_fetch(#[case] case: CatalogCase, #[case] error: Option<&str>) {
    let service = selection(
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
        unknown_catalog(case),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("https://gw.example.com/mcp/unknown")],
        fetched_tools: vec![fetched("weather")],
        allowed_servers: Vec::new(),
        resolved_toolset_ids: strings(&["t1"]),
        resolved_mcp_servers: Vec::new(),
        permission_context: Some(McpPermissionContext::default()),
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert_eq!(reads(&service.registry), 1);
    let expected_lookups = match case {
        CatalogCase::NoDatabase => Vec::new(),
        CatalogCase::NotFound | CatalogCase::LookupError => strings(&["unknown"]),
    };
    assert_eq!(lookups(&service.toolsets), expected_lookups);
    assert!(result.served.is_empty());
    assert_eq!(result.routes, vec![false]);
    assert_eq!(result.split.other_tools.len(), 1);
    assert_eq!(
        result.split.other_tools[0].server_url.as_deref(),
        Some("https://gw.example.com/mcp/unknown")
    );
    assert!(result.split.gateway_tools.is_empty());
    assert!(result.filtered_tools.is_empty());
    assert!(result.deduplicated_tools.is_empty());
    assert!(!result.permissions_applied);
    assert_eq!(
        permission_calls(&service.permissions),
        Vec::<Vec<String>>::new()
    );
    assert_eq!(
        result.permission_context,
        Some(McpPermissionContext::default())
    );
    assert_eq!(result.diagnostics.len(), usize::from(error.is_some()));
}

#[tokio::test]
async fn cached_toolset_is_served() {
    let service = selection(
        FakeRegistry::new(Vec::new()),
        FakeCatalog::new(true).serving("team-tools"),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("https://gw.example.com/mcp/team-tools")],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert_eq!(reads(&service.registry), 1);
    assert_eq!(lookups(&service.toolsets), strings(&["team-tools"]));
    assert_eq!(result.served, strings(&["team-tools"]));
    assert_eq!(result.routes, vec![true]);
    assert_eq!(result.split.gateway_tools.len(), 1);
    assert_eq!(
        result.split.gateway_tools[0].server_url.as_deref(),
        Some("litellm_proxy/mcp/team-tools")
    );
    assert!(result.split.other_tools.is_empty());
    assert!(result.diagnostics.is_empty());
}

#[tokio::test]
async fn no_gateway_tool_keeps_the_gateway_off() {
    let service = selection(
        FakeRegistry::new(Vec::new()),
        FakeCatalog::new(false),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("https://elsewhere.example/mcp"), function_tool()],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert!(!result.should_use_gateway);
    assert_eq!(reads(&service.registry), 0);
    assert!(result.served.is_empty());
    assert!(result.split.gateway_tools.is_empty());
    assert_eq!(result.split.other_tools.len(), 2);
    assert!(result.diagnostics.is_empty());
}

fn resolved_permissions() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        ("s1".to_owned(), strings(&["a", "c"])),
        ("s3".to_owned(), strings(&["d"])),
    ])
}

fn existing_context() -> McpPermissionContext {
    McpPermissionContext {
        object_permission: Some(
            serde_json::from_str(
                r#"{"object_permission_id":"perm-1","mcp_servers":["s1","s0"],"mcp_tool_permissions":{"s1":["b","a"]},"mcp_toolsets":["old"]}"#,
            )
            .unwrap(),
        ),
        explicit_grants_only: false,
    }
}

#[derive(Clone, Copy)]
enum AuthCase {
    Existing,
    Fresh,
    Failing,
}

fn permission_input(case: AuthCase) -> (FakePermissions, ResponsesMcpSelectionInput) {
    let permissions = match case {
        AuthCase::Failing => FakePermissions::failing("resolver exploded"),
        AuthCase::Existing | AuthCase::Fresh => FakePermissions::allowing(resolved_permissions()),
    };
    let context = match case {
        AuthCase::Fresh => McpPermissionContext::default(),
        AuthCase::Existing | AuthCase::Failing => existing_context(),
    };
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("litellm_proxy")],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: strings(&["t1"]),
        resolved_mcp_servers: strings(&["s2"]),
        permission_context: Some(context),
        parent_request: None,
    };
    (permissions, input)
}

fn permission_row(result: &ResponsesMcpSelectionResult) -> &LiteLLMObjectPermissionTable {
    result
        .permission_context
        .as_ref()
        .unwrap()
        .object_permission
        .as_ref()
        .unwrap()
}

#[derive(Clone, Copy)]
enum RowShape {
    Existing,
    Fresh,
}

fn assert_row(result: &ResponsesMcpSelectionResult, shape: RowShape) {
    let context = result.permission_context.as_ref().unwrap();
    let row = permission_row(result);
    assert!(context.explicit_grants_only);
    match shape {
        RowShape::Existing => {
            assert_eq!(row.object_permission_id, "perm-1");
            assert_eq!(
                row.mcp_servers,
                PermissionList(Some(strings(&["s1", "s2", "s3"])))
            );
            assert_eq!(row.mcp_toolsets, Some(Vec::<String>::new()));
            let merged = row.mcp_tool_permissions.clone().unwrap();
            assert_eq!(merged.get("s1"), Some(&strings(&["a", "b", "c"])));
            assert_eq!(merged.get("s3"), Some(&strings(&["d"])));
            assert_eq!(merged.len(), 2);
        }
        RowShape::Fresh => {
            assert_eq!(row.object_permission_id, "toolset-scope");
            assert_eq!(
                row.mcp_servers,
                PermissionList(Some(strings(&["s1", "s2", "s3"])))
            );
            assert_eq!(row.mcp_tool_permissions, Some(resolved_permissions()));
            assert_eq!(row.mcp_toolsets, None);
            assert_eq!(
                row.mcp_access_groups,
                PermissionList(Some(Vec::<String>::new()))
            );
            assert_eq!(row.agents, PermissionList(Some(Vec::<String>::new())));
        }
    }
}

fn assert_unchanged(result: &ResponsesMcpSelectionResult) {
    assert!(!result.permissions_applied);
    assert_eq!(result.permission_context, Some(existing_context()));
    assert_eq!(result.diagnostics.len(), 1);
    assert_eq!(result.diagnostics[0].level, DiagnosticLevel::Debug.as_str());
    assert_eq!(
        result.diagnostics[0].message,
        "Could not apply toolset permissions: resolver exploded"
    );
}

#[rstest]
#[case::existing_row(AuthCase::Existing)]
#[case::fresh_row(AuthCase::Fresh)]
#[case::resolver_failure(AuthCase::Failing)]
#[tokio::test]
async fn toolset_permissions(#[case] case: AuthCase) {
    let (permissions, input) = permission_input(case);
    let service = selection(
        FakeRegistry::new(Vec::new()),
        FakeCatalog::new(true),
        permissions,
    );
    let result = service.select(&input).await.unwrap();
    assert_eq!(
        permission_calls(&service.permissions),
        vec![strings(&["t1"])]
    );
    match case {
        AuthCase::Existing => assert_row(&result, RowShape::Existing),
        AuthCase::Fresh => assert_row(&result, RowShape::Fresh),
        AuthCase::Failing => assert_unchanged(&result),
    }
}

#[derive(Clone, Copy)]
enum AllowedCase {
    List,
    Filter,
    Empty,
    Absent,
}

fn allowed_tools(case: AllowedCase) -> Option<McpAllowedToolsValue> {
    match case {
        AllowedCase::List => Some(McpAllowedToolsValue::List(strings(&["weather"]))),
        AllowedCase::Filter => Some(McpAllowedToolsValue::McpToolFilter(Box::new(
            McpToolFilter {
                read_only: None,
                tool_names: Some(strings(&["weather"])),
                extra: BTreeMap::new(),
            },
        ))),
        AllowedCase::Empty => Some(McpAllowedToolsValue::List(Vec::new())),
        AllowedCase::Absent => None,
    }
}

fn allowed_input(case: AllowedCase) -> ResponsesMcpSelectionInput {
    let mut config = mcp_tool("litellm_proxy");
    config.allowed_tools = allowed_tools(case);
    ResponsesMcpSelectionInput {
        tools: vec![config],
        fetched_tools: vec![
            fetched("zapier-weather"),
            fetched("calendar"),
            fetched("explode-weather"),
            fetched("weather"),
            fetched(""),
        ],
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    }
}

#[rstest]
#[case::list_filters(AllowedCase::List, &["zapier-weather", "explode-weather", "weather"])]
#[case::object_form_is_ignored(
    AllowedCase::Filter,
    &["zapier-weather", "calendar", "explode-weather", "weather", ""]
)]
#[case::empty_list_is_ignored(
    AllowedCase::Empty,
    &["zapier-weather", "calendar", "explode-weather", "weather", ""]
)]
#[case::absent_is_ignored(
    AllowedCase::Absent,
    &["zapier-weather", "calendar", "explode-weather", "weather", ""]
)]
#[tokio::test]
async fn allowed_tools_filter(#[case] case: AllowedCase, #[case] expected: &[&str]) {
    let service = selection(
        FakeRegistry::new(Vec::new()),
        FakeCatalog::new(false),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let result = service.select(&allowed_input(case)).await.unwrap();
    assert_eq!(tool_names(&result.filtered_tools), strings(expected));
}

#[derive(Clone, Copy)]
enum ServersCase {
    One,
    None,
    Many,
}

fn allowed_servers(case: ServersCase) -> Vec<String> {
    match case {
        ServersCase::One => strings(&["only-server"]),
        ServersCase::None => Vec::new(),
        ServersCase::Many => strings(&["a", "b"]),
    }
}

fn expected_server_map(case: ServersCase) -> BTreeMap<String, String> {
    match case {
        ServersCase::One => BTreeMap::from([
            ("zapier-weather".to_owned(), "only-server".to_owned()),
            ("plain".to_owned(), "only-server".to_owned()),
        ]),
        ServersCase::None | ServersCase::Many => BTreeMap::from([
            ("zapier-weather".to_owned(), "zapier".to_owned()),
            ("plain".to_owned(), String::new()),
        ]),
    }
}

fn duplicated_tools() -> Vec<McpTool> {
    vec![
        fetched_described("zapier-weather", "first"),
        fetched_described("zapier-weather", "second"),
        fetched("plain"),
        fetched(""),
    ]
}

#[rstest]
#[case::single_server(ServersCase::One)]
#[case::no_servers(ServersCase::None)]
#[case::several_servers(ServersCase::Many)]
#[tokio::test]
async fn duplicate_tool_names(#[case] case: ServersCase) {
    let service = selection(
        FakeRegistry::new(Vec::new()),
        FakeCatalog::new(false),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("litellm_proxy")],
        fetched_tools: duplicated_tools(),
        allowed_servers: allowed_servers(case),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert_eq!(
        tool_names(&result.filtered_tools),
        strings(&["zapier-weather", "zapier-weather", "plain", ""])
    );
    assert_eq!(
        tool_names(&result.deduplicated_tools),
        strings(&["zapier-weather", "plain"])
    );
    assert_eq!(
        result.deduplicated_tools[0].description.as_deref(),
        Some("first")
    );
    assert_eq!(result.tool_server_map, expected_server_map(case));
}

#[tokio::test]
async fn diagnostics_follow_the_stage_order() {
    let service = selection(
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
        FakeCatalog::new(true).failing("broken", "lookup failed"),
        FakePermissions::failing("resolver exploded"),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![
            mcp_tool("https://gw.example.com/mcp/weather"),
            mcp_tool("https://gw.example.com/mcp/broken"),
        ],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: strings(&["t1"]),
        resolved_mcp_servers: Vec::new(),
        permission_context: Some(McpPermissionContext::default()),
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    let messages: Vec<&str> = result
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    assert_eq!(
        messages,
        vec![
            "Could not resolve 'broken' as toolset: lookup failed",
            "Could not apply toolset permissions: resolver exploded"
        ]
    );
}

#[tokio::test]
async fn served_names_skip_the_registry_without_proxy_paths() {
    let service = selection(
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
        FakeCatalog::new(true),
        FakePermissions::allowing(BTreeMap::new()),
    );
    let input = ResponsesMcpSelectionInput {
        tools: vec![mcp_tool("litellm_proxy"), function_tool()],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert_eq!(reads(&service.registry), 0);
    assert_eq!(lookups(&service.toolsets), Vec::<String>::new());
    assert!(result.served.is_empty());
    assert_eq!(result.split.gateway_tools.len(), 1);
    assert_eq!(result.split.other_tools.len(), 1);
    assert_eq!(result.routes, vec![true, false]);
    assert!(result.should_use_gateway);
}

fn name_set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[tokio::test]
async fn served_names_keep_a_registry_server_name() {
    let registry = FakeRegistry::new(vec![server(ServerKind::Weather)]);
    let catalog = FakeCatalog::new(true);
    let served = served_names(name_set(&["Weather"]), &registry, &catalog, &policy()).await;
    assert_eq!(served.names, name_set(&["Weather"]));
    assert_eq!(lookups(&catalog), Vec::<String>::new());
}

#[tokio::test]
async fn served_names_drop_an_unknown_name_without_a_database() {
    let registry = FakeRegistry::new(vec![server(ServerKind::Weather)]);
    let catalog = FakeCatalog::new(false).serving("billing");
    let served = served_names(name_set(&["billing"]), &registry, &catalog, &policy()).await;
    assert!(served.names.is_empty());
    assert_eq!(lookups(&catalog), Vec::<String>::new());
}

#[tokio::test]
async fn served_names_keep_a_toolset_name_the_catalog_has() {
    let registry = FakeRegistry::new(vec![server(ServerKind::Weather)]);
    let catalog = FakeCatalog::new(true).serving("billing");
    let requested = name_set(&["billing", "unknown"]);
    let served = served_names(requested, &registry, &catalog, &policy()).await;
    assert_eq!(served.names, name_set(&["billing"]));
    assert_eq!(lookups(&catalog), strings(&["billing", "unknown"]));
}
