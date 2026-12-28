#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_mcp::mcp::search_handlers::ports::SearchSettings as _;
use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettings;
use futures_util::future::BoxFuture;
use tokio::sync::Mutex;

use super::super::{McpState, Ports, subjects::Subjects};
use super::RequestSearch;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{empty_config, state_for};
use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
use betterlite_server_mcp::mcp::catalog_guard::headers::HeaderSanitizeContext;
use tokio::sync::OnceCell;

struct EmbeddingHooks(RecordingProxyHooks);

impl ProxyHooks for EmbeddingHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        assert_eq!(call.call_type, HookCallType::Known(CallType::Aembedding));
        self.0.pre_call_hook(call)
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.0.during_call_hook(call)
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.0.post_call_success_hook(call)
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.0.post_call_failure_hook(input)
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        self.0.post_call_response_headers_hook(call)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.0.set_prompt_templates(templates);
    }
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([
        (
            "user_id".to_owned(),
            JsonData::String("mcp-owner".to_owned()),
        ),
        (
            "api_key".to_owned(),
            JsonData::String("hashed-mcp-key".to_owned()),
        ),
    ])))
    .unwrap()
}

#[tokio::test]
async fn no_model_list_has_no_embedder() {
    let state = state_for(&empty_config());
    let index = Mutex::new(SemanticTextIndex::default());
    let search = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert!(search.llm_router().is_none());
    assert_eq!(search.agent_embedding_model(), None);
    assert_eq!(search.skill_embedding_model(), None);
    assert_eq!(
        search.mcp_tool_search_settings().unwrap(),
        MCPToolSearchSettings::default()
    );
    assert!(std::ptr::eq(search.mcp_search_index(), &index));
}

#[tokio::test]
async fn caller_reaches_embedding_hook() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: embed
    litellm_params:
      model: openai/text-embedding-3-small
      api_base: http://127.0.0.1:1/v1
      api_key: deployment-key
litellm_settings:
  mcp_tool_search: {embedding_model: embed, top_k: 7}
  agent_search_embedding_model: agent
  skill_search_embedding_model: skill",
    )
    .unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let hooks = Arc::new(EmbeddingHooks(RecordingProxyHooks::default()));
    hooks.0.set_pre_call(Ok(None));
    let service = Arc::clone(&hooks);
    install_hooks_service(&state.shared.proxy_logging, service);
    let index = Mutex::new(SemanticTextIndex::default());
    let search = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert_eq!(search.agent_embedding_model(), Some("agent"));
    assert_eq!(search.skill_embedding_model(), Some("skill"));
    let settings = search.mcp_tool_search_settings().unwrap();
    assert_eq!(settings.top_k, 7);
    let embedder = search
        .llm_router()
        .unwrap()
        .embedder(settings.embedding_model.as_deref().unwrap());
    let error = embedder.embed(&["find tool".to_owned()]).await.unwrap_err();
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let key = caller();
    let subjects = Subjects {
        auth: project(&key, None, false),
        ports: &ports,
        key: &key,
        settings: search,
        agents: OnceCell::new(),
        skills: OnceCell::new(),
    };
    assert!(subjects.embedder_for("embed", &subjects.auth).is_some());
    assert!(
        error
            .to_string()
            .contains("pre-call hooks returned no request")
    );
    let calls = hooks.0.pre_call_data();
    assert_eq!(calls.len(), 1);
    let data = calls.first().unwrap().as_ref().unwrap();
    assert_eq!(data.get("model").and_then(JsonValue::as_str), Some("embed"));
    let metadata = data.get("metadata").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        metadata
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str),
        Some("mcp-owner")
    );
    assert_eq!(
        metadata
            .get("user_api_key_hash")
            .and_then(JsonValue::as_str),
        Some("hashed-mcp-key")
    );
}

#[tokio::test]
async fn configured_search_settings() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:
  litellm_key_header_name: x-gateway-key
  mcp_client_side_auth_header_name: x-client-token
litellm_settings:
  agent_search_embedding_model: agent-embed
  skill_search_embedding_model: skill-embed",
    )
    .unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    assert_eq!(
        ports.scan.custom_key_header_name.as_deref(),
        Some("x-gateway-key")
    );
    assert_eq!(ports.scan.client_side_auth_header_name, "x-client-token");
    let scan = ports.scan().await;
    let headers = HeaderSanitizeContext::from(&scan);
    assert_eq!(headers.custom_key_header_name, Some("x-gateway-key"));
    assert_eq!(headers.client_side_auth_header_name, "x-client-token");
    let search = RequestSearch::for_caller(&state, &caller(), &ports.index).unwrap();
    assert_eq!(search.agent_embedding_model(), Some("agent-embed"));
    assert_eq!(search.skill_embedding_model(), Some("skill-embed"));
    assert!(std::ptr::eq(search.mcp_search_index(), &ports.index));
}

#[tokio::test]
async fn invalid_tool_settings_do_not_break_agent_search() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {mcp_tool_search: {top_k: 101}, agent_search_embedding_model: agents}")
    .unwrap();
    let state = state_for(&config);
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert_eq!(settings.agent_embedding_model(), Some("agents"));
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::TopKOutOfRange)
    ));
}

use crate::auth::master_database_auth::project;

#[tokio::test]
async fn invalid_threshold_is_a_search_error() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {mcp_tool_search: {similarity_threshold: 1.1}}")
    .unwrap();
    let state = state_for(&config);
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::SimilarityThresholdOutOfRange)
    ));
}
