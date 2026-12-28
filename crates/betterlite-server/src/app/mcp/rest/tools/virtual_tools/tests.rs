#![cfg(test)]

use super::super::{
    search::RequestSearch,
    tests::{operation, ports},
};
use super::{AgentSearchRequest, HandlerContext, SkillSearchRequest, Virtual};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::client::tools::result::ContentBlock;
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
use std::convert::Infallible;
use tokio::sync::Mutex;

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
        _model: Option<&str>,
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
        model: Option<&str>,
        caller: &CallerScope,
    ) -> Result<SkillSearchOutcome, SearchPortError> {
        assert_eq!(caller.user_id.as_deref(), Some("user"));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills.first().unwrap().skill_id, "granted");
        assert_eq!(model, None);
        assert_eq!(request.query, "find");
        assert_eq!(request.top_k, 3);
        Ok(SearchOutcome::EmbeddingFailed {
            reason: "skills".to_owned(),
        })
    }
}

use super::Gateway;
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
        error::GatewayError,
        operation::ProgressSink,
    },
    ops_listing::backend::{DiscoveryItems, DiscoveryKind},
};
use url::Url;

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
        Ok(vec![
            serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
                .unwrap(),
        ])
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
        backend: &Checks,
        context,
        servers: Default::default(),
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

fn auth() -> UserAPIKeyAuth {
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_search_enabled":true}}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap()
}

fn local_scope(server: Option<&str>) -> McpRequestScope {
    McpRequestScope {
        client_ip: Some("127.0.0.1".to_owned()),
        mcp_servers: server.map(|name| vec![name.to_owned()]),
        mcp_auth_header: None,
        mcp_server_auth_headers: BTreeMap::new(),
        oauth2_headers: BTreeMap::new(),
        raw_headers: Default::default(),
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
        arguments: &Default::default(),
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

use super::gateway_context;
use betterlite_mcp::{
    rest_access::headers::McpRequestHeaders, wire_compat::tool_outcome::WireCompat,
};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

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
    let target = servers.get("toolsrv").unwrap();
    assert_eq!(target.get("auth").unwrap().expose_secret(), "server");
    let tokens = context.oauth2_headers.unwrap();
    assert_eq!(tokens.get("token").unwrap().expose_secret(), "oauth");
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

#[tokio::test]
async fn live_virtual_denial() {
    let ports = ports();
    let data = RequestData::new();
    let log = ports.failure_log(&data);
    let request = VirtualToolCallRequest {
        tool_name: "ungranted",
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
    let reply = ports.virtual_tool_call(request).await;
    assert!(matches!(
        reply,
        Err(ToolCallFailure::Http { status: 403, .. })
    ));
}

#[rstest]
#[case(MCP_TOOL_SEARCH_TOOL_NAME, "[]", false)]
#[case(AGENT_SEARCH_TOOL_NAME, "agent search needs", true)]
#[tokio::test]
async fn live_search(#[case] tool_name: &str, #[case] expected: &str, #[case] is_error: bool) {
    let ports = ports();
    let key = auth();
    let request = VirtualSearchCall {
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
    use crate::api::mcp_rest_tools::ports::ToolListPorts as _;
    use betterlite_auth::auth_key_lookup::key_identity;
    use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
    use betterlite_mcp::rest_access::{
        acting::ActingPorts as _, allowed::AccessContexts as _, user_tokens::UserTokenReads as _,
    };
    use betterlite_server_mcp::mcp::ops_gateway::backend::context_headers;
    let ports = ports();
    let user = auth();
    let mut server: MCPServer =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    server.fields.disallowed_tools = Some(vec!["other".to_owned()]);
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *ports.mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![server.clone()], Vec::new());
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
    let input = operation(caller);
    let allowed = ports
        .request_scope(ScopedCall::from_context(&input))
        .await
        .unwrap();
    assert_eq!(allowed.len(), 1);
    let scoped = ports
        .call_scope(ScopedCall::from_context(&input))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    let names = ["missing".to_owned()];
    let listing = ports
        .list_tools(
            ListingCall {
                headers: context_headers(&input),
                names: Some(&names),
                client_ip: None,
                proxy_mode: false,
            },
            false,
        )
        .await;
    assert!(listing.is_err());
    assert!(ports.toolset_by_name("missing").await.is_err());
    assert!(ports.stored_credential("user", "toolsrv").await.is_err());
    assert!(ports.user_credentials("user").await.is_err());
}

#[tokio::test]
async fn key_permissions_and_client_checks() {
    use crate::api::{
        mcp_rest_tool_execution::ports::ToolCallPorts, mcp_rest_tools::ports::ToolListPorts,
    };
    use betterlite_mcp::{
        request_headers::raw_headers::RawHeaders, rest_access::acting::ActingPorts as _,
    };
    use betterlite_server_mcp::mcp::tool_precheck::checks::KeyTeamToolAccess as _;
    let ports = ports();
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_permissions":{"toolsrv":["serialize"]}}}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let bad = RawHeaders::from_pairs(&[(b"bad header", b"x")]).unwrap();
    assert!(ToolListPorts::reject_client(&ports, &bad, &key).is_err());
    assert!(ToolCallPorts::reject_client(&ports, &bad, &key).is_err());
    let valid = RawHeaders::from_pairs(&[(b"trace", b"abc")]).unwrap();
    ToolCallPorts::reject_client(&ports, &valid, &key).unwrap();
    assert!(ports.apply_toolset_scope(&key, "missing").await.is_err());
    assert!(
        ports
            .is_tool_allowed_for_server("serialize", "toolsrv", &key)
            .await
            .unwrap()
    );
    assert!(
        !ports
            .is_tool_allowed_for_server("other", "toolsrv", &key)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn gateway_errors() {
    use betterlite_server_mcp::mcp::ops_auth::{PreparedHeaders, ServerAuth};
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
    assert!(ports.call_tool(call, None).await.is_err());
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
    assert!(ports.execute_tool(execute, None).await.is_err());
    let server =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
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
    assert!(ports.get_prompt(detail(), prompt).await.is_err());
    assert!(
        ports
            .read_resource(detail(), Url::parse("file:///missing").unwrap())
            .await
            .is_err()
    );
    let headers = [("invalid header".to_owned(), SecretString::from("bad"))];
    let input = EnrichCall {
        body: data,
        auth: context.user_api_key_auth.as_ref().unwrap(),
        raw_headers: &headers,
        client_ip: None,
    };
    assert!(ports.enrich_logging(input).await.is_err());
}

#[tokio::test]
async fn subject_grants() {
    use super::super::{McpState, Ports, subjects::Subjects};
    use crate::routes::tests::state_for;
    use betterlite_config::loader::ConfigLoader;
    use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
    use tokio::sync::OnceCell;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {disable_agents_for_internal_users: true}")
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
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
    assert!(
        service
            .check_feature_access_for_user(&caller, FeatureName::Agents)
            .await
            .is_err()
    );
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
    assert!(service.accessible_skills(&caller).await.is_err());
    service.skills.set(Vec::new()).unwrap();
    let result = service
        .search_skills(
            SkillSearchRequest {
                query: "find",
                top_k: 2,
            },
            &[],
            None,
            &caller,
        )
        .await
        .unwrap();
    assert!(matches!(result, SearchOutcome::NotConfigured { .. }));
}

use crate::auth::master_database_auth::project;
