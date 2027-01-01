#![cfg(test)]

use std::{collections::BTreeMap, ptr::addr_eq, sync::Arc};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::{
    deployment_construction::RouterConstruction, settings::JsonValue,
};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_semantic::SemanticTextIndex;
use betterlite_server_mcp::{
    agent_endpoints::search::AgentEmbedders as _,
    mcp::{
        catalog_guard::headers::HeaderSanitizeContext, search_handlers::ports::SearchSettings as _,
        tool_search::settings::MCPToolSearchSettings,
    },
};
use futures_util::future::BoxFuture;
use tokio::sync::{Mutex, OnceCell};

use super::{
    super::{
        subjects::Subjects,
        tests::{configured, ports_for},
    },
    RequestSearch,
};
use crate::{
    failure_hook::hook::FailureHookInput,
    guardrails::{
        callback_caps::errors::{HttpException, ProxyHookError},
        pre_call_hook::prompt::PromptTemplates,
    },
    proxy_logging::{
        ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall},
        state::callbacks::install_hooks_service,
        testing::RecordingProxyHooks,
    },
    routes::tests::{empty_config, state_for},
    state::ServerState,
};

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
    let data =
        serde_json::from_str(r#"{"user_id":"mcp-owner","api_key":"hashed-mcp-key"}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap()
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
    assert!(addr_eq(search.mcp_search_index(), &raw const index));
}

const EMBEDDING_CONFIG: &str = "model_list:
  - model_name: embed
    litellm_params:
      model: openai/text-embedding-3-small
      api_base: http://127.0.0.1:1/v1
      api_key: deployment-key
litellm_settings:
  mcp_tool_search: {embedding_model: embed, top_k: 7}
  agent_search_embedding_model: agent
  skill_search_embedding_model: skill";

#[tokio::test]
async fn caller_reaches_embedding_hook() {
    let state = configured(EMBEDDING_CONFIG);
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
    check_subject_embedder(&state, search);
    assert!(
        error
            .to_string()
            .contains("pre-call hooks returned no request")
    );
    let calls = hooks.0.pre_call_data();
    assert_eq!(calls.len(), 1);
    let data = calls.first().unwrap().as_ref().unwrap();
    assert_eq!(data.get("model").and_then(JsonValue::as_str), Some("embed"));
    let metadata = data.get("metadata").unwrap();
    assert_eq!(metadata["user_api_key_user_id"], "mcp-owner");
    assert_eq!(metadata["user_api_key_hash"], "hashed-mcp-key");
}

fn check_subject_embedder(state: &Arc<ServerState>, search: RequestSearch<'_>) {
    let ports = ports_for(state);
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
}

#[tokio::test]
async fn configured_search_settings() {
    let state = configured(
        "general_settings:
  litellm_key_header_name: x-gateway-key
  mcp_client_side_auth_header_name: x-client-token
litellm_settings:
  agent_search_embedding_model: agent-embed
  skill_search_embedding_model: skill-embed",
    );
    let ports = ports_for(&state);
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
    assert!(addr_eq(search.mcp_search_index(), &raw const ports.index));
}

#[tokio::test]
async fn invalid_tool_settings_do_not_break_agent_search() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let state = configured(
        "litellm_settings: {mcp_tool_search: {top_k: 101}, agent_search_embedding_model: agents}",
    );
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
async fn db_override_mcp_tool_search() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let state = configured("litellm_settings: {mcp_tool_search: {top_k: 7}}");
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert_eq!(settings.mcp_tool_search_settings().unwrap().top_k, 7);
    let overrides = &state.shared.config_sync.runtime_overrides;
    let stored = r#"{"top_k": 3, "core_tools": ["search"]}"#;
    overrides.set("mcp_tool_search", serde_json::from_str(stored).unwrap());
    let read = settings.mcp_tool_search_settings().unwrap();
    assert_eq!(read.top_k, 3);
    assert_eq!(read.core_tools, ["search"]);
    overrides.set("mcp_tool_search", JsonValue::Null);
    assert_eq!(
        settings.mcp_tool_search_settings().unwrap(),
        MCPToolSearchSettings::default()
    );
    let out_of_range = serde_json::from_str(r#"{"top_k": 101}"#).unwrap();
    overrides.set("mcp_tool_search", out_of_range);
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::TopKOutOfRange)
    ));
    let wrong_type = serde_json::from_str(r#"{"top_k": 3, "core_tools": "search"}"#).unwrap();
    overrides.set("mcp_tool_search", wrong_type);
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::Invalid(_))
    ));
}

#[tokio::test]
async fn configured_tool_settings_of_the_wrong_type_keep_their_cause() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let state = configured("litellm_settings: {mcp_tool_search: {top_k: 3, core_tools: search}}");
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::Invalid(cause)) if cause.is_data()
    ));
}

#[tokio::test]
async fn invalid_threshold_is_a_search_error() {
    use betterlite_server_mcp::mcp::tool_search::settings::MCPToolSearchSettingsError;
    let state = configured("litellm_settings: {mcp_tool_search: {similarity_threshold: 1.1}}");
    let index = Mutex::new(SemanticTextIndex::default());
    let settings = RequestSearch::for_caller(&state, &caller(), &index).unwrap();
    assert!(matches!(
        settings.mcp_tool_search_settings(),
        Err(MCPToolSearchSettingsError::SimilarityThresholdOutOfRange)
    ));
}
