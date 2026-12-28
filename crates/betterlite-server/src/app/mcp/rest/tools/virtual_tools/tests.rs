#![cfg(test)]

use super::super::{search::RequestSearch, tests::ports};
use super::{AgentSearchRequest, HandlerContext, SkillSearchRequest, Virtual};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::{
    client::tools::result::ContentBlock,
    wire_compat::tool_outcome::{TextResult, ToolOutcome},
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
        ports::{McpDenial, McpOperations, SearchPortError, SearchPorts, ToolExecution},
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
        Ok(Vec::new())
    }
    async fn search_skills(
        &self,
        request: SkillSearchRequest<'_>,
        _skills: &[AccessibleSkill],
        _model: Option<&str>,
        _caller: &CallerScope,
    ) -> Result<SkillSearchOutcome, SearchPortError> {
        assert_eq!((request.query, request.top_k), ("find", 3));
        Ok(SearchOutcome::EmbeddingFailed {
            reason: "skills".to_owned(),
        })
    }
}

#[async_trait]
impl McpOperations for Checks {
    async fn list_mcp_tools(
        &self,
        _caller: &CallerScope,
        scope: &McpRequestScope,
        proxy_mode: bool,
    ) -> Result<Vec<MCPTool>, SearchPortError> {
        assert_eq!(scope.client_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(proxy_mode, scope.mcp_servers.is_some());
        Ok(Vec::new())
    }
    async fn get_allowed_mcp_servers(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
    ) -> Result<Vec<String>, SearchPortError> {
        Ok(vec!["toolsrv".to_owned()])
    }
    async fn raise_denied_scoped_mcp_access(
        &self,
        _caller: &CallerScope,
        _scope: &McpRequestScope,
        _names: &[String],
    ) -> McpDenial {
        panic!("allowed server")
    }
    async fn execute_mcp_tool(
        &self,
        call: ToolExecution<'_>,
    ) -> Result<ToolOutcome, SearchPortError> {
        assert_eq!(call.tool_name, "echo");
        assert_eq!(call.allowed_servers, ["toolsrv"]);
        assert_eq!(
            call.guardrail_context
                .and_then(|guard| guard.model.as_deref()),
            Some("MCP: echo")
        );
        assert!(call.arguments.contains_key("obj"));
        Ok(ToolOutcome::Text(TextResult {
            text: "executed".to_owned(),
        }))
    }
}

fn auth() -> UserAPIKeyAuth {
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_search_enabled":true}}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap()
}

fn user_scope() -> CallerScope {
    CallerScope {
        user_id: Some("user".to_owned()),
        ..CallerScope::default()
    }
}

fn context<'call>(
    scope: &'call McpRequestScope,
    caller: &'call CallerScope,
    settings: &'call RequestSearch<'call>,
) -> HandlerContext<'call> {
    HandlerContext {
        scope,
        caller,
        settings,
        ports: &Checks,
        operations: &Checks,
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
    let scope = McpRequestScope {
        client_ip: Some("127.0.0.1".to_owned()),
        ..McpRequestScope::default()
    };
    let caller = user_scope();
    let guard: GuardrailContext = serde_json::from_str(r#"{"model":"MCP: echo"}"#).unwrap();
    let tools = Virtual {
        context: context(&scope, &caller, &settings),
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
    let reply = Box::pin(dispatch_virtual_mcp_tool(&tools, &tools, call)).await;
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
    let scope = McpRequestScope {
        client_ip: Some("127.0.0.1".to_owned()),
        mcp_servers: Some(vec!["toolsrv".to_owned()]),
        ..McpRequestScope::default()
    };
    let caller = CallerScope::default();
    let tools = Virtual {
        context: context(&scope, &caller, &settings),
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
    let ports = ports();
    let user = auth();
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&ports.state, &user, &index).unwrap();
    let scope = McpRequestScope::default();
    let caller = user_scope();
    let guard: GuardrailContext = serde_json::from_str(r#"{"metadata":{"tag":"blue"}}"#).unwrap();
    let arguments = serde_json::from_str(r#"{"tool_name":"echo"}"#).unwrap();
    let raw = [("authorization".to_owned(), SecretString::from("private"))];
    for guardrails in [None, Some(&guard)] {
        let tools = Virtual {
            context: context(&scope, &caller, &settings),
            guardrails,
        };
        let request = VirtualLoggingRequest {
            name: "mcp_tool_call",
            arguments: &arguments,
            auth: &user,
            raw_headers: &raw,
            client_ip: None,
        };
        let log = tools.build(request).await.unwrap();
        let data = log.call_details().unwrap();
        assert_eq!(
            data.get("name"),
            Some(&Json::Text("mcp_tool_call".to_owned()))
        );
        assert_eq!(
            data.get("arguments"),
            Some(&Json::Object(arguments.clone()))
        );
        let metadata = guardrails.map(|value| Json::Object(value.metadata.clone()));
        assert_eq!(data.get("metadata"), metadata.as_ref());
        assert!(!data.contains_key("raw_headers"));
        assert!(!data.contains_key("user_api_key_auth"));
    }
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
