#![cfg(test)]

use std::{collections::BTreeMap, convert::Infallible};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::{
    client::tools::result::ContentBlock, request_headers::raw_headers::RawHeaders,
};
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};
use betterlite_server_mcp::mcp::{
    catalog_guard::types::MCPTool,
    hook_payloads::GuardrailContext,
    ops_execution::virtual_dispatch::{
        VirtualCall, VirtualProxyCall, VirtualTools as _, dispatch_virtual_mcp_tool,
    },
    search_handlers::{
        ports::{McpOperations as _, SearchPortError, SearchPorts, ToolExecution},
        types::{
            AccessibleAgent, AccessibleSkill, AgentSearchOutcome, CallerScope, McpRequestScope,
            SearchOutcome, SkillSearchOutcome,
        },
    },
    tool_search::{
        AGENT_SEARCH_TOOL_NAME, MCP_PROXY_SCHEMA_TOOL_NAME, MCP_TOOL_CALL_TOOL_NAME,
        MCP_TOOL_SEARCH_TOOL_NAME, SKILL_SEARCH_TOOL_NAME,
    },
};
use chrono::Utc;
use rstest::rstest;
use tokio::sync::{Mutex, OnceCell};

use super::{
    super::{
        Ports,
        search::RequestSearch,
        subjects::Subjects,
        tests::{configured, operation, ports, ports_for, registry_with, tool_server},
    },
    AgentSearchRequest, HandlerContext, SkillSearchRequest, Virtual,
};

struct Checks;
#[async_trait]
impl SearchPorts for Checks {
    async fn check_feature_access_for_user(
        &self,
        caller: &CallerScope,
        feature: FeatureName,
    ) -> Result<(), FeatureAccessError<Infallible>> {
        assert_eq!(feature, FeatureName::Agents);
        assert_eq!(caller.user_id.as_deref(), Some("user"));
        Ok(())
    }
    async fn accessible_agents(
        &self,
        caller: &CallerScope,
    ) -> Result<Vec<AccessibleAgent>, SearchPortError> {
        assert_eq!(caller.user_id.as_deref(), Some("user"));
        Ok(Vec::new())
    }
    async fn search_agents(
        &self,
        request: AgentSearchRequest<'_>,
        _agents: &[AccessibleAgent],
        _embedding_model: Option<&str>,
        _caller: &CallerScope,
    ) -> Result<AgentSearchOutcome, SearchPortError> {
        assert_eq!((request.query, request.top_k), ("find", 3));
        Ok(SearchOutcome::NotConfigured {
            reason: "agents".to_owned(),
        })
    }
    async fn accessible_skills(
        &self,
        caller: &CallerScope,
    ) -> Result<Vec<AccessibleSkill>, SearchPortError> {
        assert_eq!(caller.user_id.as_deref(), Some("user"));
        Ok(vec![AccessibleSkill {
            skill_id: "granted".to_owned(),
            description: None,
            display_title: None,
        }])
    }
    async fn search_skills(
        &self,
        request: SkillSearchRequest<'_>,
        skills: &[AccessibleSkill],
        embedding_model: Option<&str>,
        caller: &CallerScope,
    ) -> Result<SkillSearchOutcome, SearchPortError> {
        assert_eq!(caller.user_id.as_deref(), Some("user"));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills.first().unwrap().skill_id, "granted");
        assert_eq!(embedding_model, None);
        assert_eq!(request.query, "find");
        assert_eq!(request.top_k, 3);
        Ok(SearchOutcome::EmbeddingFailed {
            reason: "skills".to_owned(),
        })
    }
}

use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, ReadResourceResult,
};
use betterlite_mcp::{
    client::tools::result::{CallToolResult, ToolCallResult},
    faults::list_outcomes::AggregateToolListing,
    server_record::MCPServer,
};
use betterlite_server_mcp::mcp::{
    ops_execution::types::RequestData,
    ops_gateway::{
        backend::{
            DetailCall, EnrichCall, ExecuteCall, GatewayBackend, ListingCall, ScopedCall, ToolCall,
        },
        context::OperationContext,
        error::GatewayError,
        operation::ProgressSink,
    },
    ops_listing::backend::{DiscoveryItems, DiscoveryKind},
};
use url::Url;

use super::Gateway;

#[async_trait]
impl GatewayBackend for Checks {
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        log_to_spendlogs: bool,
    ) -> Result<AggregateToolListing<MCPTool>, GatewayError> {
        assert_eq!(call.client_ip, Some("127.0.0.1"));
        assert!(call.headers.auth.is_some());
        assert_eq!(call.proxy_mode, call.names.is_some());
        assert!(!log_to_spendlogs);
        Ok(AggregateToolListing {
            tools: Vec::new(),
            outcomes: Vec::new(),
        })
    }
    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        assert_eq!(call.client_ip, Some("127.0.0.1"));
        assert!(call.auth.is_some());
        Ok(vec![tool_server()])
    }
    async fn denial(&self, call: ScopedCall<'_>) -> GatewayError {
        assert_eq!(call.names.unwrap(), ["private"]);
        GatewayError::Http {
            status: 403,
            detail: serde_json::from_str(r#""denied""#).unwrap(),
        }
    }
    async fn execute_tool(
        &self,
        call: ExecuteCall<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        assert_eq!(call.name, "echo");
        assert_eq!(
            call.allowed_servers.first().unwrap().fields.server_id,
            "toolsrv"
        );
        assert_eq!(
            call.guardrail_context
                .and_then(|guard| guard.model.as_deref()),
            Some("MCP: echo")
        );
        assert!(call.arguments.contains_key("obj"));
        assert!(call.credentials.auth.is_some());
        assert_eq!(call.credentials.client_ip, Some("127.0.0.1"));
        assert!(progress.is_none());
        Ok(ToolCallResult::Complete(
            serde_json::from_str(
                r#"{"content":[{"type":"text","text":"executed"}],"isError":false}"#,
            )
            .unwrap(),
        ))
    }
    async fn discover(&self, _kind: DiscoveryKind, _call: ListingCall<'_>) -> DiscoveryItems {
        panic!("no discovery for a virtual call")
    }
    async fn call_scope(&self, _call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError> {
        panic!("virtual calls require the client IP filter")
    }
    async fn get_prompt(
        &self,
        _call: DetailCall<'_>,
        _params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, GatewayError> {
        panic!("no prompt request")
    }
    async fn read_resource(
        &self,
        _call: DetailCall<'_>,
        _url: Url,
    ) -> Result<ReadResourceResult, GatewayError> {
        panic!("no resource request")
    }
    async fn call_tool(
        &self,
        _call: ToolCall<'_>,
        _progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError> {
        panic!("expected an authorized execution")
    }
    async fn dispatch_virtual(
        &self,
        _call: VirtualCall<'_>,
    ) -> Result<Option<CallToolResult>, GatewayError> {
        panic!("must not recurse")
    }
    async fn enrich_logging(&self, _call: EnrichCall<'_>) -> Result<RequestData, GatewayError> {
        panic!("REST already ran the pre-call step")
    }
}

fn gateway(scope: &McpRequestScope) -> Gateway<'static> {
    let mut context = operation(auth());
    context.client_ip.clone_from(&scope.client_ip);
    context.mcp_servers.clone_from(&scope.mcp_servers);
    Gateway {
        root: "/tenant",
        log: None,
        backend: &Checks,
        context,
        servers: OnceCell::new(),
        data: RequestData::new(),
    }
}
#[tokio::test]
async fn scoped_denial_and_missing_grant() {
    let scope = McpRequestScope::default();
    let caller = user_scope();
    let operations = gateway(&scope);
    let denial = operations
        .raise_denied_scoped_mcp_access(&caller, &scope, &["private".to_owned()])
        .await;
    assert_eq!(denial.detail, "denied");
    let call = ToolExecution {
        scope: &scope,
        caller: &caller,
        tool_name: "echo",
        arguments: &BTreeMap::new(),
        allowed_servers: &["toolsrv".to_owned()],
        requested_server_id: None,
        guardrail_context: None,
    };
    let error = operations.execute_mcp_tool(call).await.unwrap_err();
    assert!(error.detail.contains("not allowed"));
}

use super::super::tests::authorized_user as auth;

fn local_scope(server: Option<&str>) -> McpRequestScope {
    McpRequestScope {
        client_ip: Some("127.0.0.1".to_owned()),
        mcp_servers: server.map(|name| vec![name.to_owned()]),
        mcp_auth_header: None,
        mcp_server_auth_headers: BTreeMap::new(),
        oauth2_headers: BTreeMap::new(),
        raw_headers: RawHeaders::default(),
    }
}

fn user_scope() -> CallerScope {
    CallerScope {
        user_id: Some("user".to_owned()),
        team_id: None,
        end_user_id: None,
        api_key_hash: None,
        role: None,
    }
}

fn context<'call>(
    scope: &'call McpRequestScope,
    caller: &'call CallerScope,
    settings: &'call RequestSearch<'call>,
    operations: &'call Gateway<'call>,
) -> HandlerContext<'call> {
    HandlerContext {
        scope,
        caller,
        settings,
        ports: &Checks,
        operations,
    }
}

#[rstest]
#[case(AGENT_SEARCH_TOOL_NAME, "agents", true)]
#[case(SKILL_SEARCH_TOOL_NAME, "skills", true)]
#[case(MCP_TOOL_SEARCH_TOOL_NAME, "[]", false)]
#[case(MCP_TOOL_CALL_TOOL_NAME, "executed", false)]
#[tokio::test]
async fn dispatches_virtual_requests(
    #[case] name: &str,
    #[case] text: &str,
    #[case] is_error: bool,
) {
    let ports = ports();
    let user = auth();
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&ports.state, &user, &index).unwrap();
    let scope = local_scope(None);
    let caller = user_scope();
    let operations = gateway(&scope);
    let guard: GuardrailContext = serde_json::from_str(r#"{"model":"MCP: echo"}"#).unwrap();
    let tools = Virtual {
        context: context(&scope, &caller, &settings, &operations),
        guardrails: Some(&guard),
    };
    let arguments = serde_json::from_str(
        r#"{"query":"find","top_k":"3","tool_name":"echo","arguments":{"obj":true}}"#,
    )
    .unwrap();
    let call = VirtualCall {
        name,
        arguments: Some(&arguments),
        auth: Some(&user),
        raw_headers: &[],
        client_ip: scope.client_ip.as_deref(),
        mcp_proxy_mode: false,
        start_time: Utc::now().fixed_offset(),
    };
    let reply = Box::pin(dispatch_virtual_mcp_tool(&tools, &operations, call)).await;
    let result = reply.unwrap().unwrap();
    assert_eq!(result.is_error, is_error);
    assert!(
        matches!(result.content.as_slice(),[ContentBlock::Text(content)] if content.text==text)
    );
}

#[tokio::test]
async fn proxy_unknown_id() {
    let ports = ports();
    let user = auth();
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&ports.state, &user, &index).unwrap();
    let scope = local_scope(Some("toolsrv"));
    let caller = CallerScope::default();
    let operations = gateway(&scope);
    let tools = Virtual {
        context: context(&scope, &caller, &settings, &operations),
        guardrails: None,
    };
    let request = VirtualProxyCall {
        name: MCP_PROXY_SCHEMA_TOOL_NAME,
        arguments: &BTreeMap::new(),
        logging: None,
    };
    assert!(tools.proxy(request).await.unwrap().is_error);
}

use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::ops_execution::virtual_dispatch::{
    VirtualLogging as _, VirtualLoggingRequest,
};
#[tokio::test]
async fn keeps_call_details_without_credentials() {
    let user = auth();
    let mut operations = gateway(&McpRequestScope::default());
    operations.data=serde_json::from_str(r#"{"name":"mcp_tool_call","arguments":{"tool_name":"echo"},"metadata":{"tag":"blue"},"raw_headers":{"authorization":"private"},"user_api_key_auth":"private"}"#).unwrap();
    let arguments = serde_json::from_str(r#"{"tool_name":"echo"}"#).unwrap();
    let raw = [("authorization".to_owned(), SecretString::from("private"))];
    let request = VirtualLoggingRequest {
        name: "mcp_tool_call",
        arguments: &arguments,
        auth: &user,
        raw_headers: &raw,
        client_ip: None,
    };
    let log = operations.build(request).await.unwrap();
    let data = log.call_details().unwrap();
    assert_eq!(
        data.get("name"),
        Some(&Json::Text("mcp_tool_call".to_owned()))
    );
    assert_eq!(
        data.get("arguments"),
        Some(&Json::Object(arguments.clone()))
    );
    assert_eq!(data.get("metadata"), operations.data.get("metadata"));
    assert!(!data.contains_key("raw_headers"));
    assert!(!data.contains_key("user_api_key_auth"));
}

use betterlite_mcp::{
    rest_access::headers::McpRequestHeaders, wire_compat::tool_outcome::WireCompat,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::gateway_context;

#[test]
fn gateway_credentials_are_separate() {
    let raw_headers = BTreeMap::from([("trace".to_owned(), SecretString::from("abc"))]);
    let oauth = BTreeMap::from([("token".to_owned(), SecretString::from("oauth"))]);
    let server_auth_headers = BTreeMap::from([(
        "toolsrv".to_owned(),
        BTreeMap::from([("auth".to_owned(), SecretString::from("server"))]),
    )]);
    let mcp = McpRequestHeaders {
        raw_headers,
        mcp_auth_header: Some(SecretString::from("shared")),
        server_auth_headers,
    };
    let context = gateway_context(&auth(), &mcp, &oauth, Some("10.0.0.1"));
    assert!(context.user_api_key_auth.is_some());
    assert_eq!(context.wire_compat, WireCompat::Legacy);
    assert!(!context.mcp_proxy_mode);
    assert_eq!(context.client_ip.as_deref(), Some("10.0.0.1"));
    assert_eq!(context.mcp_auth_header.unwrap().expose_secret(), "shared");
    assert_eq!(
        context.raw_headers.first().unwrap().1.expose_secret(),
        "abc"
    );
    let servers = context.mcp_server_auth_headers.unwrap();
    let target = &servers["toolsrv"];
    assert_eq!(target["auth"].expose_secret(), "server");
    let tokens = context.oauth2_headers.unwrap();
    assert_eq!(tokens["token"].expose_secret(), "oauth");
}

#[tokio::test]
async fn rejects_changed_grant() {
    let scope = local_scope(None);
    let caller = user_scope();
    let operations = gateway(&scope);
    let allowed = operations
        .get_allowed_mcp_servers(&caller, &scope)
        .await
        .unwrap();
    assert_eq!(allowed, ["toolsrv"]);
    let call = ToolExecution {
        scope: &scope,
        caller: &caller,
        tool_name: "echo",
        arguments: &BTreeMap::new(),
        allowed_servers: &["other".to_owned()],
        requested_server_id: None,
        guardrail_context: None,
    };
    let failure = operations.execute_mcp_tool(call).await.unwrap_err();
    assert_eq!(failure.detail, "User not allowed to call this tool.");
}

use crate::api::mcp_rest_tool_execution::{
    failure::ToolCallFailure,
    ports::{ToolCallLogs as _, ToolCallPorts as _, VirtualSearchCall, VirtualToolCallRequest},
};

async fn virtual_call(ports: &Ports, tool_name: &str) -> Result<CallToolResult, ToolCallFailure> {
    let data = RequestData::new();
    let log = ports.failure_log(&data);
    let request = VirtualToolCallRequest {
        root: None,
        tool_name,
        arguments: &data,
        auth: &auth(),
        client_ip: Some("10.0.0.1"),
        mcp: &McpRequestHeaders {
            raw_headers: BTreeMap::new(),
            mcp_auth_header: None,
            server_auth_headers: BTreeMap::new(),
        },
        oauth2_headers: &BTreeMap::new(),
        guardrail_context: &GuardrailContext::default(),
        log: log.as_ref(),
        request_data: &data,
    };
    Box::pin(ports.virtual_tool_call(request)).await
}

#[tokio::test]
async fn live_virtual_denial() {
    let reply = virtual_call(&ports(), "ungranted").await;
    assert!(matches!(
        reply,
        Err(ToolCallFailure::Http { status: 403, .. })
    ));
}

use axum::{Router, routing::get};
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin as _;
use serde_json::json;
use tempfile::NamedTempFile;
use tokio::{net::TcpListener, task::JoinSet};

#[tokio::test]
async fn virtual_call_after_alias_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/items", get(|| async { "configured" }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let spec = NamedTempFile::new().unwrap();
    let document = json!({
        "openapi":"3.0.3","info":{"title":"Items","version":"1"},
        "paths":{"/items":{"get":{"operationId":"read","responses":{"200":{"description":"ok"}}}}}
    });
    tokio::fs::write(spec.path(), document.to_string())
        .await
        .unwrap();
    let services = ports();
    let registry = &services.mcp.core.registry;
    let servers = json!({"items":{"server_id":"toolsrv","alias":"foo","transport":"http",
        "url":url,"spec_path":spec.path(),"allow_all_keys":true,"available_on_public_internet":true}});
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let row = serde_json::from_value(json!({"server_id":"db","server_name":"foo","alias":"bar",
        "transport":"http","url":"https://db.test","spec_path":spec.path()}))
    .unwrap();
    registry.add(&row).await.unwrap();
    assert!(registry.tools.get_tool("bar-read").is_some());
    registry.reload_servers_from_database().await.unwrap();
    assert!(registry.tools.get_tool("bar-read").is_none());
    assert_eq!(registry.owners.read().unwrap().mapping["read"], "foo");
    assert_eq!(registry.owners.read().unwrap().mapping["foo-read"], "foo");
    let result = virtual_call(&services, "foo-read").await.unwrap();
    assert!(!result.is_error);
    assert!(
        matches!(result.content.as_slice(), [ContentBlock::Text(text)] if text.text == "configured")
    );
    tasks.shutdown().await;
}

#[rstest]
#[case(MCP_TOOL_SEARCH_TOOL_NAME, "[]", false)]
#[case(AGENT_SEARCH_TOOL_NAME, "agent search needs", true)]
#[tokio::test]
async fn live_search(#[case] tool_name: &str, #[case] expected: &str, #[case] is_error: bool) {
    let ports = ports();
    let key = auth();
    let request = VirtualSearchCall {
        root: None,
        tool_name,
        query: "find",
        top_k: Some(&Json::Text("2".to_owned())),
        auth: &key,
        client_ip: Some("10.0.0.1"),
        mcp: &McpRequestHeaders {
            raw_headers: BTreeMap::new(),
            mcp_auth_header: None,
            server_auth_headers: BTreeMap::new(),
        },
        oauth2_headers: &BTreeMap::new(),
    };
    let result = ports.virtual_search(request).await.unwrap();
    assert_eq!(result.is_error, is_error);
    assert!(
        matches!(result.content.as_slice(),[ContentBlock::Text(content)] if content.text.starts_with(expected))
    );
    let args = RequestData::from([("query".to_owned(), Json::Text("find".to_owned()))]);
    let forwarded = VirtualCall {
        name: tool_name,
        arguments: Some(&args),
        auth: Some(&key),
        raw_headers: &[],
        client_ip: None,
        mcp_proxy_mode: false,
        start_time: Utc::now().fixed_offset(),
    };
    let second = ports.dispatch_virtual(forwarded).await.unwrap().unwrap();
    assert_eq!(second.is_error, is_error);
    assert!(
        matches!(second.content.as_slice(),[ContentBlock::Text(content)] if content.text.starts_with(expected))
    );
}

#[tokio::test]
async fn catalog_grants() {
    use betterlite_auth::auth_key_lookup::key_identity;
    use betterlite_mcp::rest_access::{acting::ActingPorts as _, allowed::AccessContexts as _};

    use crate::api::mcp_rest_tools::ports::ToolListPorts as _;
    let ports = ports();
    let user = auth();
    let mut server = tool_server();
    server.fields.disallowed_tools = Some(vec!["other".to_owned()]);
    *ports.mcp.core.registry.servers.write().await = registry_with(server.clone(), Vec::new());
    let tools: Vec<MCPTool> = serde_json::from_str(
        r#"[{"name":"serialize","inputSchema":{}},{"name":"other","inputSchema":{}}]"#,
    )
    .unwrap();
    let filtered = ports.filter_allowed_tools(tools, &server);
    assert_eq!(
        filtered
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["serialize"]
    );
    assert_eq!(ports.aggregate_server_key(&server), "toolsrv");
    let caller = ports.acting_user_auth(&user).await.unwrap();
    assert_eq!(user_scope().user_id, key_identity(&caller).user_id);
    assert!(!ports.contexts(&caller).await.unwrap().is_empty());
    assert_eq!(ports.allowed_servers(&caller).await.unwrap(), ["toolsrv"]);
    let key_tools = ports
        .filter_key_permissions(filtered, "toolsrv", &caller)
        .await
        .unwrap();
    assert_eq!(key_tools.len(), 1);
    check_scope_and_unavailable_stores(&ports, &operation(caller)).await;
}

async fn check_scope_and_unavailable_stores(ports: &Ports, input: &OperationContext) {
    use betterlite_mcp::rest_access::{
        acting::ActingPorts as _, error::RestAccessError, user_tokens::UserTokenReads as _,
    };
    use betterlite_server_mcp::mcp::ops_gateway::backend::context_headers;
    let allowed = ports
        .request_scope(ScopedCall::from_context(input))
        .await
        .unwrap();
    assert_eq!(allowed.len(), 1);
    let scoped = ports
        .call_scope(ScopedCall::from_context(input))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    let names = ["missing".to_owned()];
    let listing = ports
        .list_tools(
            ListingCall {
                headers: context_headers(input),
                names: Some(&names),
                client_ip: None,
                proxy_mode: false,
            },
            false,
        )
        .await;
    listing.unwrap_err();
    ports.toolset_by_name("missing").await.unwrap_err();
    assert!(matches!(
        ports.stored_credential("user", "toolsrv").await,
        Err(RestAccessError::Port(_))
    ));
    assert!(matches!(
        ports.user_credentials("user").await,
        Err(RestAccessError::Port(_))
    ));
}

#[tokio::test]
async fn key_permissions_and_client_checks() {
    use betterlite_mcp::{
        request_headers::raw_headers::RawHeaders, rest_access::acting::ActingPorts as _,
    };
    use betterlite_server_mcp::mcp::tool_precheck::checks::KeyTeamToolAccess as _;

    use crate::api::{
        mcp_rest_tool_execution::ports::ToolCallPorts, mcp_rest_tools::ports::ToolListPorts,
    };
    let ports = ports();
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_permissions":{"toolsrv":["serialize"]}}}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let bad = RawHeaders::from_pairs(&[(b"bad header", b"x")]).unwrap();
    ToolListPorts::reject_client(&ports, &bad, &key)
        .await
        .unwrap_err();
    ToolCallPorts::reject_client(&ports, &bad, &key)
        .await
        .unwrap_err();
    let valid = RawHeaders::from_pairs(&[(b"trace", b"abc")]).unwrap();
    ToolCallPorts::reject_client(&ports, &valid, &key)
        .await
        .unwrap();
    ports
        .apply_toolset_scope(&key, "missing")
        .await
        .unwrap_err();
    let allowed = |name| ports.is_tool_allowed_for_server(name, "toolsrv", &key);
    assert!(allowed("serialize").await.unwrap());
    assert!(!allowed("other").await.unwrap());
}

#[tokio::test]
async fn gateway_errors() {
    use betterlite_server_mcp::mcp::ops_gateway::backend::RequestCredentials;
    let ports = ports();
    let user = auth();
    let context = operation(user);
    let data = RequestData::new();
    let call = ToolCall {
        name: "absent",
        arguments: None,
        allowed_servers: &[],
        credentials: RequestCredentials::from_context(&context),
        request_data: &data,
        wire_compat: WireCompat::Legacy,
        start_time: Utc::now().fixed_offset(),
    };
    ports.call_tool(call, None).await.unwrap_err();
    let execute = ExecuteCall {
        name: "absent",
        arguments: &data,
        allowed_servers: &[],
        requested_server_id: None,
        credentials: RequestCredentials::from_context(&context),
        guardrail_context: None,
        request_data: &data,
        wire_compat: WireCompat::Legacy,
        start_time: Utc::now().fixed_offset(),
    };
    ports.execute_tool(execute, None).await.unwrap_err();
    check_discovery_and_enrichment_errors(&ports, &context, data).await;
}

async fn check_discovery_and_enrichment_errors(
    ports: &Ports,
    context: &OperationContext,
    data: RequestData,
) {
    use betterlite_server_mcp::mcp::ops_auth::{PreparedHeaders, ServerAuth};
    let server = tool_server();
    let detail = || DetailCall {
        server: &server,
        headers: PreparedHeaders {
            auth: Some(ServerAuth::Token(SecretString::from("token"))),
            extra: None,
        },
        auth: context.user_api_key_auth.as_ref(),
        raw_headers: &[],
        client_ip: None,
    };
    let prompt = GetPromptRequestParams {
        name: "absent".to_owned(),
        arguments: None,
    };
    ports.get_prompt(detail(), prompt).await.unwrap_err();
    ports
        .read_resource(detail(), Url::parse("file:///missing").unwrap())
        .await
        .unwrap_err();
    let headers = [("invalid header".to_owned(), SecretString::from("bad"))];
    let input = EnrichCall {
        body: data,
        auth: context.user_api_key_auth.as_ref().unwrap(),
        raw_headers: &headers,
        client_ip: None,
    };
    ports.enrich_logging(input).await.unwrap_err();
}

#[tokio::test]
async fn subject_grants() {
    use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
    let state = configured("general_settings: {disable_agents_for_internal_users: true}");
    let ports = ports_for(&state);
    let key = auth();
    let service = Subjects {
        auth: project(&key, None, false),
        ports: &ports,
        key: &key,
        settings: RequestSearch::for_caller(&state, &key, &ports.index).unwrap(),
        agents: OnceCell::new(),
        skills: OnceCell::new(),
    };
    let caller = user_scope();
    service
        .check_feature_access_for_user(&caller, FeatureName::Agents)
        .await
        .unwrap_err();
    let owner = &service.auth;
    assert!(owner.principal.source_key.0.is_some());
    assert!(service.embedder_for("embedding", owner).is_none());
    let request = AgentSearchRequest {
        query: "find",
        top_k: 2,
    };
    let missing = service
        .search_agents(request, &[], Some("embedding"), &caller)
        .await
        .unwrap_err();
    assert_eq!(missing.detail, "missing search grants");
    service.agents.set(Vec::new()).unwrap();
    let agents = service
        .search_agents(request, &[], Some("embedding"), &caller)
        .await
        .unwrap();
    assert!(
        matches!(agents, SearchOutcome::NotConfigured { reason } if reason.starts_with("agent search needs a model_list"))
    );
    check_skill_search(&service, &caller).await;
}

async fn check_skill_search(service: &Subjects<'_>, caller: &CallerScope) {
    service.accessible_skills(caller).await.unwrap_err();
    service.skills.set(Vec::new()).unwrap();
    let result = service
        .search_skills(
            SkillSearchRequest {
                query: "find",
                top_k: 2,
            },
            &[],
            None,
            caller,
        )
        .await
        .unwrap();
    assert!(matches!(result, SearchOutcome::NotConfigured { .. }));
}

use crate::auth::master_database_auth::project;

#[test]
fn virtual_challenge_survives_search() {
    use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
    use betterlite_server_mcp::mcp::ops_execution::error::ExecutionError;
    use betterlite_server_mcp::mcp::search_handlers::error::SearchHandlerError;
    let upstream = UpstreamAuthError {
        status_code: 401,
        server_name: "toolsrv".to_owned(),
        www_authenticate: Some("Bearer realm=scope".to_owned()),
    };
    let error = GatewayError::from(ExecutionError::UpstreamAuth(upstream));
    let handler = SearchHandlerError::Port(super::port_error(error));
    assert!(
        matches!(ToolCallFailure::from(handler),ToolCallFailure::UpstreamAuth(challenge)
        if challenge.status_code==401 && challenge.server_name=="toolsrv" && challenge.www_authenticate.as_deref()==Some("Bearer realm=scope"))
    );
}

#[rstest]
#[case(100, false)]
#[case(101, true)]
#[tokio::test]
async fn configured_search_limit(#[case] limit: u16, #[case] invalid: bool) {
    let state = configured(&format!(
        "litellm_settings: {{mcp_tool_search: {{top_k: {limit}}}}}"
    ));
    let ports = ports_for(&state);
    let key = auth();
    let mcp = McpRequestHeaders {
        raw_headers: BTreeMap::new(),
        mcp_auth_header: None,
        server_auth_headers: BTreeMap::new(),
    };
    let oauth = BTreeMap::new();
    let request = |tool_name| VirtualSearchCall {
        root: None,
        tool_name,
        query: "find",
        top_k: None,
        auth: &key,
        client_ip: None,
        mcp: &mcp,
        oauth2_headers: &oauth,
    };
    let result = ports
        .virtual_search(request(MCP_TOOL_SEARCH_TOOL_NAME))
        .await
        .unwrap();
    assert_eq!(result.is_error, invalid);
    let agent = ports
        .virtual_search(request(AGENT_SEARCH_TOOL_NAME))
        .await
        .unwrap();
    assert!(
        matches!(agent.content.as_slice(),[ContentBlock::Text(text)] if text.text.starts_with("agent search needs"))
    );
}

use super::super::tests::{ManagedProbe, install_managed};
use crate::routes::tests::state_for;
use betterlite_config::loader::ConfigLoader;

#[rstest]
#[case::scalar_direct(None, None, "/gateway", false)]
#[case::scalar_virtual(None, None, "/gateway", true)]
#[case::override_direct(Some("/tenant"), None, "/tenant", false)]
#[case::override_virtual(Some("/tenant"), None, "/tenant", true)]
#[case::proxy_direct(
    Some("/tenant"),
    Some("https://proxy.example/edge"),
    "https://proxy.example/edge",
    false
)]
#[case::proxy_virtual(
    Some("/tenant"),
    Some("https://proxy.example/edge"),
    "https://proxy.example/edge",
    true
)]
#[tokio::test]
async fn byok_roots(
    #[case] root: Option<&str>,
    #[case] proxy: Option<&str>,
    #[case] base: &str,
    #[case] nested: bool,
) {
    let mut lookup = BTreeMap::from([("SERVER_ROOT_PATH".to_owned(), "/gateway".to_owned())]);
    lookup.extend(proxy.map(|url| ("PROXY_BASE_URL".to_owned(), url.to_owned())));
    let config = ConfigLoader { lookup }
        .load("general_settings: {}")
        .unwrap();
    let ports = ports_for(&state_for(&config));
    let mut server = tool_server();
    server.fields.is_byok = true;
    install_managed(&ports, &server).await;
    let expected = format!("Bearer resource_metadata=\"{base}/v1/mcp/oauth/protected-resource\"");
    let caller = auth();
    let probe = ManagedProbe {
        ports: &ports,
        server: &server,
        caller: &caller,
        root,
        arguments: &RequestData::new(),
    };
    let failure = probe
        .reject(nested, ports.failure_log(&RequestData::new()).as_ref())
        .await;
    check_byok_challenge(&failure, &expected);
}

fn check_byok_challenge(failure: &ToolCallFailure, expected: &str) {
    let ToolCallFailure::Http {
        status, headers, ..
    } = failure
    else {
        panic!("expected BYOK challenge")
    };
    assert_eq!(*status, 401);
    assert_eq!(headers["WWW-Authenticate"], expected);
}

#[rstest]
#[case::direct(false)]
#[case::virtual_call(true)]
#[tokio::test]
async fn missing_user_environment(#[case] nested: bool) {
    let services = ports();
    let server = serde_json::from_str::<MCPServer>(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"http://127.0.0.1:1","static_headers":{"x-token":"${TOKEN}"},"env_vars":[{"name":"TOKEN","scope":"user"}]}"#).unwrap();
    let fields = serde_json::from_str(r#"{"object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_search_enabled":true}}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    install_managed(&services, &server).await;
    let data = RequestData::new();
    let probe = ManagedProbe {
        ports: &services,
        server: &server,
        caller: &caller,
        root: None,
        arguments: &data,
    };
    let failure = probe
        .reject(nested, services.failure_log(&data).as_ref())
        .await;
    assert_eq!(failure.reply(None).status, 412);
    let ToolCallFailure::MissingUserEnvVars(detail) = failure else {
        panic!("expected missing env vars");
    };
    assert_eq!(detail.error, "missing_user_env_vars");
    assert_eq!(detail.server_id, "toolsrv");
    assert_eq!(detail.server_name.as_deref(), Some("toolsrv"));
    assert_eq!(detail.missing, ["TOKEN"]);
    assert_eq!(detail.setup_url, "/ui/mcp-servers?fill_env_vars=toolsrv");
}

#[rstest]
#[case::direct(false)]
#[case::virtual_call(true)]
#[tokio::test]
async fn deep_arguments_keep_object(#[case] virtual_call: bool) {
    use super::super::tests::filtered_ports;
    let services = filtered_ports("pre_mcp_call", false).await;
    let server = tool_server();
    install_managed(&services, &server).await;
    let nested = (0..101_usize).fold(Json::Text("safe".to_owned()), |child, _level| {
        Json::List(vec![child])
    });
    let args = RequestData::from([("nested".to_owned(), nested)]);
    let probe = ManagedProbe {
        ports: &services,
        server: &server,
        caller: &auth(),
        root: None,
        arguments: &args,
    };
    let failure = probe
        .reject(virtual_call, services.failure_log(&args).as_ref())
        .await;
    let ToolCallFailure::Http { status, detail, .. } = failure else {
        panic!("expected guardrail rejection");
    };
    assert_eq!(status, 400);
    assert!(detail["error"].as_str().unwrap().contains("nests deeper"));
}
