#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::websearch_request_hooks::Settings;
use betterlite_config::types::Config;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticLogging, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, FollowupMessage, JsonMap};
use betterlite_core::api::messages_native_execute::seams::SearchRequest;
use betterlite_core::routes::CallType;
use betterlite_core::search::SearchOptions;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::search::provider::SearchQuery;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception as _;
use betterlite_websearch::anthropic_followup::plan::AnthropicFollowup;
use betterlite_websearch::call_transformation::outcome::SearchResult;
use betterlite_websearch::chat_responses_followup::ChatResponsesFollowup;
use betterlite_websearch::chat_responses_followup::search::SearchExecutor;
use betterlite_websearch::execution::capabilities::ProviderCapabilities as _;
use betterlite_websearch::execution::runner::SearchCall;
use betterlite_websearch::loop_eligibility::WebSearchInterceptionState;
use betterlite_websearch::native_blocks::ResponseJson;
use betterlite_websearch::records::RichWebSearchInput;
use betterlite_websearch::search_tool_access::authorization::{
    SearchToolAccessError, SearchToolAuthorizer,
};
use betterlite_websearch::search_tool_access::hook_kwargs::SearchHookKwargs;
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataValue, SearchRequestMetadata,
};
use betterlite_websearch::search_tool_access::tool_selection::SearchToolConfig;
use betterlite_websearch::websearch_request_hooks::WebSearchInterceptionLogger;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::json;
use serde_json::value::RawValue;

use super::super::list::SdkCallbackEntry;
use super::super::{BuildInputs, Slot};
use super::adapter::WebsearchRegistration;
use super::caller::caller;
use super::capabilities::NativeSearch;
use super::error::CallbackError;
use super::runner::search_request;
use super::search::{RouterSearch, SearchParts, search_tool_config};
use super::{CALLBACK_NAME, WebSearchCallback, build};
use crate::routes::tests::state_for;

mod chat_hooks;

const MODEL: &str = "claude-sonnet-4-20250514";
const QUERY: &str = "weather in paris";
const NATIVE_TOOL: &str = r#"[{"type": "web_search_20250305", "name": "web_search"}]"#;
const ENABLED: &str = "litellm_settings:\n  websearch_interception_params:\n    enabled_providers: [anthropic, openai]\n";
const BOTH: &str = "litellm_settings:\n  websearch_interception_params:\n    enabled_providers: [openai]\ncallback_settings:\n  websearch_interception:\n    enabled_providers: [anthropic]\n";
const CALLBACK_ONLY: &str =
    "callback_settings:\n  websearch_interception:\n    enabled_providers: [anthropic]\n";
const NO_LIST: &str =
    "litellm_settings:\n  websearch_interception_params:\n    search_tool_name: probe\n";
const PROBE_TOOL: &str = "litellm_settings:\n  websearch_interception_params:\n    enabled_providers: [anthropic, openai]\nsearch_tools:\n  - search_tool_name: probe\n    litellm_params:\n      search_provider: perplexity\n      api_key: probe-key\n      api_base: http://127.0.0.1:9\n";
const ANTHROPIC_CALL: &str = r#"{"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-20250514", "content": [{"type": "tool_use", "id": "toolu_1", "name": "litellm_web_search", "input": {"query": "weather in paris"}}], "stop_reason": "tool_use"}"#;
const ANTHROPIC_TEXT: &str = r#"{"id": "msg_1", "type": "message", "role": "assistant", "content": [{"type": "text", "text": "sunny"}], "stop_reason": "end_turn"}"#;
const ANTHROPIC_TOOLS: &str = r#"[{"name": "litellm_web_search", "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}}]"#;
const CHAT_CALL: &str = r#"{"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "litellm_web_search", "arguments": "{\"query\": \"weather in paris\"}"}}]}}]}"#;
const CHAT_TOOLS: &str = r#"[{"type": "function", "function": {"name": "litellm_web_search"}}]"#;
const RESPONSES_CALL: &str = r#"{"id": "resp_1", "object": "response", "output": [{"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "litellm_web_search", "arguments": "{\"query\": \"weather in paris\"}"}]}"#;
const RESPONSES_TOOLS: &str = r#"[{"type": "function", "name": "litellm_web_search"}]"#;
const ONE_MESSAGE: &str = r#"[{"role": "user", "content": "weather in paris"}]"#;
const THINKING_CALL: &str = r#"{"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-20250514", "content": [{"type": "thinking", "thinking": "look it up", "signature": "sig-1"}, {"type": "tool_use", "id": "toolu_1", "name": "litellm_web_search", "input": {"query": "weather in paris"}}], "stop_reason": "tool_use"}"#;
const LOOP_PARAMS: &str =
    r#"{"model": "anthropic/claude-sonnet-4-20250514", "custom_llm_provider": "anthropic"}"#;
const SECOND_TOOL_ANSWER: &str = r#"{"id": "second-search", "results": [{"title": "Paris weather", "url": "https://weather.example.test/paris", "snippet": "Sunny from the second tool.", "date": "2025-01-11", "last_updated": "2025-01-12"}]}"#;
// the second tool's api_base is the test's fixture server, appended by the test
const TWO_TOOLS: &str = "litellm_settings:\n  websearch_interception_params:\n    enabled_providers: [openai]\n    search_tool_name: second\nsearch_tools:\n  - search_tool_name: first\n    litellm_params:\n      search_provider: tavily\n      api_key: first-key\n      api_base: http://127.0.0.1:9\n  - search_tool_name: second\n    litellm_params:\n      search_provider: perplexity\n      api_key: second-key\n";

#[derive(Default)]
struct RecordedSearches {
    queries: Mutex<Vec<String>>,
}

impl RecordedSearches {
    fn recorded(&self) -> Vec<String> {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl SearchExecutor for RecordedSearches {
    async fn execute_search(
        &self,
        query: &str,
        _kwargs: &JsonMap,
        _rich: Option<RichWebSearchInput>,
    ) -> SearchResult {
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.to_owned());
        SearchResult::Succeeded {
            text: "Paris: sunny, 21C".to_owned(),
            response: None,
        }
    }
}

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn built(source: &str) -> SdkCallbackEntry {
    let config = loaded(source);
    let state = state_for(&config);
    build(&BuildInputs {
        config: &config,
        shared: &state.shared,
    })
    .unwrap()
}

fn parts(source: &str) -> SearchParts {
    let config = loaded(source);
    let state = state_for(&config);
    SearchParts::new(&config, &state.shared)
}

// a callback whose plan builders search through the test's executor instead of the router's tools
fn recording(searches: &Arc<RecordedSearches>) -> Arc<dyn AgenticCallback> {
    let settings = Settings {
        enabled_providers: vec!["anthropic".to_owned(), "openai".to_owned()],
        search_tool_name: None,
        max_agentic_loops: None,
    };
    let executor: Arc<dyn SearchExecutor> = Arc::<RecordedSearches>::clone(searches);
    Arc::new(WebSearchCallback {
        gate: WebSearchInterceptionState {
            enabled_providers: Some(settings.enabled_providers.clone()),
        },
        search: Arc::new(RouterSearch {
            enabled_providers: settings.enabled_providers.clone(),
            search_tool_name: None,
            parts: parts(""),
        }),
        logger: WebSearchInterceptionLogger::from(settings),
        followup: AnthropicFollowup {
            followup: ChatResponsesFollowup { search: executor },
        },
    })
}

fn request(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn raw(text: &str) -> Box<RawValue> {
    RawValue::from_string(text.to_owned()).unwrap()
}

fn listed(text: &str) -> Vec<FollowupMessage> {
    serde_json::from_str(text).unwrap()
}

fn messages_kwargs(provider: &str) -> String {
    format!(
        r#"{{"model": "{MODEL}", "tools": {NATIVE_TOOL}, "litellm_params": {{"custom_llm_provider": "{provider}"}}}}"#
    )
}

async fn pre_request(source: &str, provider: &str) -> Option<RequestMap> {
    let hook = built(source).pre_request.unwrap();
    let mut kwargs = request(&messages_kwargs(provider));
    hook.pre_request(MODEL, &[], &mut kwargs).await.unwrap()
}

#[tokio::test]
async fn install_gives_one_entry_with_four_views_over_one_object() {
    let config = loaded("litellm_settings:\n  callbacks: [websearch_interception]\n");
    let state = state_for(&config);
    let slot = &state.sdk_callbacks;
    slot.install(&config, &state.shared).unwrap();
    let list = slot.snapshot().unwrap();
    assert_eq!(list.names(), ["websearch_interception"]);
    let deployment = list.deployment_hooks();
    let agentic = list.agentic_callbacks();
    let pre_request_hooks = list.pre_request_hooks();
    let searches = list.search_short_circuits();
    assert_eq!(
        (
            deployment.len(),
            agentic.len(),
            pre_request_hooks.len(),
            searches.len()
        ),
        (1_usize, 1_usize, 1_usize, 1_usize)
    );
    let object = Arc::as_ptr(&agentic[0]);
    assert!(ptr::addr_eq(Arc::as_ptr(&deployment[0]), object));
    assert!(ptr::addr_eq(Arc::as_ptr(&pre_request_hooks[0]), object));
    assert!(ptr::addr_eq(Arc::as_ptr(&searches[0]), object));
    assert_eq!(agentic[0].callback_name(), CALLBACK_NAME);
    assert_eq!(pre_request_hooks[0].callback_name(), CALLBACK_NAME);
    assert_eq!(searches[0].callback_name(), CALLBACK_NAME);
}

#[rstest]
#[case::litellm_settings_win(BOTH, "openai", true)]
#[case::callback_settings_lose(BOTH, "anthropic", false)]
#[case::callback_settings_alone(CALLBACK_ONLY, "anthropic", true)]
#[case::missing_list_means_bedrock(NO_LIST, "bedrock", true)]
#[case::missing_list_skips_anthropic(NO_LIST, "anthropic", false)]
#[case::no_params_means_bedrock("", "bedrock", true)]
#[case::no_params_skip_openai("", "openai", false)]
#[tokio::test]
async fn params_from_litellm_settings_win_and_a_missing_list_means_bedrock(
    #[case] source: &str,
    #[case] provider: &str,
    #[case] rewritten: bool,
) {
    assert_eq!(pre_request(source, provider).await.is_some(), rewritten);
}

#[tokio::test]
async fn overrides_report_should_run_build_plan_and_post_response() {
    let callbacks = built("");
    assert_eq!(callbacks.name, CALLBACK_NAME);
    assert_eq!(
        callbacks.agentic.unwrap().overrides(),
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: true,
            cleanup: false,
        }
    );
}

#[tokio::test]
async fn the_pre_request_view_rewrites_the_native_tool_for_an_enabled_provider() {
    let rewritten = pre_request(ENABLED, "anthropic").await.unwrap();
    let value = serde_json::to_value(&rewritten).unwrap();
    assert_eq!(
        value.pointer("/tools/0/name"),
        Some(&json!("litellm_web_search"))
    );
    assert_eq!(value.pointer("/tools/1"), None);
    assert_eq!(
        rewritten.get("_websearch_interception_emit_native_blocks"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn the_pre_request_view_leaves_a_disabled_provider_alone() {
    let hook = built("").pre_request.unwrap();
    let mut kwargs = request(&messages_kwargs("anthropic"));
    let outcome = hook.pre_request(MODEL, &[], &mut kwargs).await.unwrap();
    assert!(outcome.is_none());
    assert_eq!(kwargs, request(&messages_kwargs("anthropic")));
}

#[rstest]
#[case::enabled("openai", Some("litellm_web_search"))]
#[case::disabled("bedrock", None)]
#[tokio::test]
async fn the_deployment_view_converts_the_chat_tool(
    #[case] provider: &str,
    #[case] name: Option<&str>,
) {
    let hook = built(ENABLED).deployment.unwrap();
    let mut kwargs = request(&format!(
        r#"{{"model": "gpt-4o-mini", "custom_llm_provider": "{provider}", "tools": {NATIVE_TOOL}}}"#
    ));
    let outcome = hook
        .pre_call_deployment_hook(&mut kwargs, Some(CallType::Acompletion))
        .await
        .unwrap();
    let value = serde_json::to_value(&outcome).unwrap();
    assert_eq!(
        value
            .pointer("/tools/0/function/name")
            .and_then(ResponseJson::as_str),
        name
    );
}

#[rstest]
#[case::search_call(ANTHROPIC_CALL, "anthropic", Some("anthropic"))]
#[case::disabled_provider(ANTHROPIC_CALL, "bedrock", None)]
#[case::text_answer(ANTHROPIC_TEXT, "anthropic", None)]
#[tokio::test]
async fn the_gate_runs_for_a_litellm_web_search_call(
    #[case] body: &str,
    #[case] provider: &str,
    #[case] format: Option<&str>,
) {
    let callback = built(ENABLED).agentic.unwrap();
    let response = raw(body);
    let tools = listed(ANTHROPIC_TOOLS);
    let kwargs = map("{}");
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: MODEL,
            messages: &[],
            tools: Some(tools.as_slice()),
            stream: false,
            custom_llm_provider: provider,
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert_eq!(gate.run, format.is_some());
    assert_eq!(
        gate.tools
            .get("response_format")
            .map(|found| serde_json::from_str::<String>(found.get()).unwrap())
            .as_deref(),
        format
    );
}

async fn planned(
    searches: &Arc<RecordedSearches>,
    body: &str,
    tools: &str,
    kwargs: &JsonMap,
    logging: Option<&AgenticLogging>,
) -> AgenticLoopPlan {
    let callback = recording(searches);
    let response = raw(body);
    let listed_tools = listed(tools);
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: MODEL,
            messages: &[],
            tools: Some(listed_tools.as_slice()),
            stream: false,
            custom_llm_provider: "anthropic",
            kwargs,
        })
        .await
        .unwrap();
    assert!(gate.run);
    let messages = listed(ONE_MESSAGE);
    let optional_params = map("{}");
    callback
        .build_agentic_loop_plan(&AgenticLoopCall {
            tools: &gate.tools,
            model: MODEL,
            messages: &messages,
            response: &response,
            optional_params: &optional_params,
            logging,
            stream: false,
            kwargs,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_agentic_plan_runs_the_search_and_patches_the_messages() {
    let searches = Arc::new(RecordedSearches::default());
    let plan = planned(&searches, ANTHROPIC_CALL, ANTHROPIC_TOOLS, &map("{}"), None).await;
    assert_eq!(searches.recorded(), [QUERY]);
    let value = serde_json::to_value(plan).unwrap();
    assert_eq!(value.pointer("/run_agentic_loop"), Some(&json!(true)));
    assert_eq!(
        value.pointer("/request_patch/messages/0/content"),
        Some(&json!(QUERY))
    );
    assert_eq!(
        value.pointer("/request_patch/messages/1/content/0/type"),
        Some(&json!("tool_use"))
    );
    assert_eq!(
        value.pointer("/request_patch/messages/2/content/0/type"),
        Some(&json!("tool_result"))
    );
    assert_eq!(
        value.pointer("/request_patch/messages/2/content/0/tool_use_id"),
        Some(&json!("toolu_1"))
    );
    let result = value.pointer("/request_patch/messages/2").unwrap();
    assert!(result.to_string().contains("Paris: sunny, 21C"));
}

#[rstest]
#[case::chat(CHAT_CALL, CHAT_TOOLS, "chat_completions")]
#[case::responses(RESPONSES_CALL, RESPONSES_TOOLS, "responses")]
#[tokio::test]
async fn the_agentic_plan_reads_the_surface_the_gate_detected(
    #[case] body: &str,
    #[case] tools: &str,
    #[case] surface: &str,
) {
    let searches = Arc::new(RecordedSearches::default());
    let kwargs = map(&format!(r#"{{"_agentic_loop_api_surface": "{surface}"}}"#));
    let plan = planned(&searches, body, tools, &kwargs, None).await;
    assert_eq!(searches.recorded(), [QUERY]);
    assert!(plan.run_agentic_loop);
}

#[rstest]
#[case::native_blocks(
    r#"{"websearch_native_blocks": [{"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "q"}}]}"#,
    Some("server_tool_use"),
    2_usize
)]
#[case::no_blocks("{}", Some("text"), 1_usize)]
#[case::empty_blocks(r#"{"websearch_native_blocks": []}"#, Some("text"), 1_usize)]
#[tokio::test]
async fn post_response_puts_the_native_blocks_first(
    #[case] metadata: &str,
    #[case] first: Option<&str>,
    #[case] blocks: usize,
) {
    let callback = built("").agentic.unwrap();
    let plan = AgenticLoopPlan {
        metadata: map(metadata),
        run_agentic_loop: false,
        request_patch: None,
        response_override: None,
        terminate: false,
        stop_reason: None,
    };
    let response = raw(r#"{"content": [{"type": "text", "text": "sunny"}]}"#);
    let answered = callback
        .post_agentic_loop_response(response, &plan, &map("{}"))
        .await
        .unwrap();
    let value: ResponseJson = serde_json::from_str(answered.get()).unwrap();
    assert_eq!(
        value
            .pointer("/content/0/type")
            .and_then(ResponseJson::as_str),
        first
    );
    assert_eq!(
        value
            .pointer("/content")
            .and_then(ResponseJson::as_array)
            .map(Vec::len),
        Some(blocks)
    );
}

#[rstest]
#[case::native_provider(MODEL, "anthropic", false)]
#[case::disabled_provider("gpt-4o-mini", "bedrock", false)]
#[case::non_native_provider("gpt-4o-mini", "openai", true)]
#[tokio::test]
async fn the_search_view_answers_for_a_provider_without_native_search(
    #[case] model: &str,
    #[case] provider: &str,
    #[case] answered: bool,
) {
    let search = built(PROBE_TOOL).search.unwrap();
    let messages: Vec<Json> = serde_json::from_str(ONE_MESSAGE).unwrap();
    let tools: Vec<Json> = serde_json::from_str(NATIVE_TOOL).unwrap();
    let kwargs = IndexMap::new();
    let outcome = search
        .try_short_circuit_search(&SearchRequest {
            model,
            messages: &messages,
            tools: Some(tools.as_slice()),
            provider: Some(provider),
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert_eq!(outcome.is_some(), answered);
    let Some(response) = outcome else {
        return;
    };
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(value.pointer("/model"), Some(&json!(model)));
    assert_eq!(
        value.pointer("/content/0/type"),
        Some(&json!("server_tool_use"))
    );
    assert_eq!(value.pointer("/content/0/input/query"), Some(&json!(QUERY)));
    assert_eq!(
        value.pointer("/content/1/type"),
        Some(&json!("web_search_tool_result"))
    );
    assert_eq!(value.pointer("/content/2/type"), Some(&json!("text")));
}

fn probe_tool() -> SearchToolConfig {
    SearchToolConfig {
        search_tool_name: Some("probe".to_owned()),
        search_provider: Some("perplexity".to_owned()),
        litellm_params: IndexMap::new(),
    }
}

fn key_kwargs(bucket: &str, key_tools: &str, team: &str) -> String {
    let key = format!(
        r#"{{"token": "hashed", "team_id": "team-1", "object_permission": {{"object_permission_id": "key-perm", "search_tools": {key_tools}}}{team}}}"#
    );
    match bucket {
        "litellm_params" => {
            format!(r#"{{"litellm_params": {{"metadata": {{"user_api_key_auth": {key}}}}}}}"#)
        }
        top => format!(r#"{{"{top}": {{"user_api_key_auth": {key}}}}}"#),
    }
}

#[rstest]
#[case::allowed_everywhere("metadata", r#"["probe"]"#, r#"["probe"]"#, None)]
#[case::empty_lists_allow("metadata", "[]", "[]", None)]
#[case::key_denies("metadata", r#"["other"]"#, r#"["probe"]"#, Some("Key not allowed"))]
#[case::team_denies("metadata", r#"["probe"]"#, r#"["other"]"#, Some("Team not allowed"))]
#[case::litellm_metadata_key("litellm_metadata", r#"["other"]"#, "[]", Some("Key not allowed"))]
#[case::nested_key("litellm_params", r#"["other"]"#, "[]", Some("Key not allowed"))]
#[tokio::test]
async fn the_caller_grants_check_the_key_and_the_team_permission(
    #[case] bucket: &str,
    #[case] key_tools: &str,
    #[case] team_tools: &str,
    #[case] denial: Option<&str>,
) {
    let team = format!(
        r#", "team_object_permission": {{"object_permission_id": "team-perm", "search_tools": {team_tools}}}"#
    );
    let message = denied(&key_kwargs(bucket, key_tools, &team)).await;
    assert_eq!(message.as_deref(), denial);
}

#[tokio::test]
async fn a_team_without_a_permission_row_leaves_the_tool_open() {
    let text = key_kwargs("metadata", r#"["probe"]"#, "");
    assert_eq!(denied(&text).await, None);
}

#[tokio::test]
async fn a_request_without_a_key_is_not_checked() {
    assert_eq!(denied("{}").await, None);
}

// the denial's subject, as "Key not allowed", or None when the caller may use the probe tool
async fn denied(text: &str) -> Option<String> {
    let hook_kwargs: SearchHookKwargs = serde_json::from_str(text).unwrap();
    let authorizer = SearchToolAuthorizer {
        grants_port: caller(&map(text)).unwrap().grants,
    };
    match authorizer
        .authorize(&probe_tool(), Some(&hook_kwargs))
        .await
    {
        Ok(()) => None,
        Err(SearchToolAccessError::Grants(grant)) => grant
            .to_string()
            .split(" to access")
            .next()
            .map(str::to_owned),
    }
}

fn params(text: &str) -> IndexMap<String, Box<RawValue>> {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn search_request_carries_every_tool_parameter() {
    let tool_params = params(
        r#"{"api_key": "sk-probe", "api_base": "http://search.test", "timeout": 2.5, "max_results": 3, "search_domain_filter": ["a.test"], "max_tokens_per_page": 100, "country": "US", "extra_headers": {"x-probe": "1"}, "safe": true}"#,
    );
    let mut metadata = SearchRequestMetadata::new();
    metadata.insert(
        "user_api_key_hash".to_owned(),
        SearchMetadataValue::Text("hashed".to_owned()),
    );
    let built_request = search_request(&SearchCall {
        query: SearchQuery::Single(QUERY.to_owned()),
        search_provider: "tavily",
        params: &tool_params,
        metadata: Some(&metadata),
    })
    .unwrap();
    assert_eq!(built_request.query, Json::Text(QUERY.to_owned()));
    assert_eq!(built_request.search_provider, "tavily");
    assert_eq!(
        built_request.options,
        SearchOptions {
            max_results: Some(3),
            search_domain_filter: Some(vec!["a.test".to_owned()]),
            max_tokens_per_page: Some(100),
            country: Some("US".to_owned()),
        }
    );
    assert_eq!(
        built_request
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-probe")
    );
    assert_eq!(
        built_request.api_base.as_deref(),
        Some("http://search.test")
    );
    assert_eq!(built_request.timeout, Some(Duration::from_millis(2500)));
    assert_eq!(
        built_request
            .extra_headers
            .get("x-probe")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        built_request.kwargs.keys().collect::<Vec<_>>(),
        ["safe", "litellm_metadata"]
    );
    assert_eq!(
        serde_json::to_value(built_request.kwargs.get("litellm_metadata")).unwrap(),
        json!({"user_api_key_hash": "hashed"})
    );
}

#[tokio::test]
async fn search_request_without_metadata_adds_no_litellm_metadata() {
    let tool_params = params("{}");
    let built_request = search_request(&SearchCall {
        query: SearchQuery::Multiple(vec!["a".to_owned(), "b".to_owned()]),
        search_provider: "perplexity",
        params: &tool_params,
        metadata: None,
    })
    .unwrap();
    assert_eq!(
        built_request.query,
        Json::List(vec![Json::Text("a".to_owned()), Json::Text("b".to_owned())])
    );
    assert!(built_request.kwargs.is_empty());
    assert!(built_request.extra_headers.is_empty());
    assert_eq!(built_request.timeout, None);
    assert!(built_request.api_key.is_none());
}

#[rstest]
#[case::text_timeout(r#"{"timeout": "sk-secret-value"}"#, Some("timeout"))]
#[case::text_key(r#"{"api_key": ["sk-secret-value"]}"#, Some("api_key"))]
#[case::negative_timeout(r#"{"timeout": -1.0}"#, None)]
#[tokio::test]
async fn search_request_names_only_the_bad_parameter(
    #[case] text: &str,
    #[case] path: Option<&str>,
) {
    let tool_params = params(text);
    let failure = search_request(&SearchCall {
        query: SearchQuery::Single(QUERY.to_owned()),
        search_provider: "perplexity",
        params: &tool_params,
        metadata: None,
    })
    .unwrap_err();
    assert!(!failure.to_string().contains("sk-secret-value"));
    let found = match failure {
        CallbackError::Parameter { path: named } => Some(named),
        CallbackError::Timeout(_) => None,
        CallbackError::Json(_)
        | CallbackError::Key(_)
        | CallbackError::Tools(_)
        | CallbackError::Request(_)
        | CallbackError::Gate(_)
        | CallbackError::Plan(_)
        | CallbackError::Transformation(_)
        | CallbackError::Followup(_)
        | CallbackError::MissingToolCalls => Some("other".to_owned()),
    };
    assert_eq!(found.as_deref(), path);
}

#[test]
fn search_tool_config_keeps_the_tools_own_credentials_and_parameters() {
    let tool = SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some("probe".to_owned()),
        litellm_params: serde_json::from_str(
            r#"{"search_provider": "tavily", "api_key": "sk-probe", "api_base": "http://search.test", "max_results": 3}"#,
        )
        .unwrap(),
        search_tool_info: None,
    };
    let config = search_tool_config(&tool).unwrap();
    assert_eq!(config.search_tool_name.as_deref(), Some("probe"));
    assert_eq!(config.search_provider.as_deref(), Some("tavily"));
    let found: Vec<(&str, &str)> = config
        .litellm_params
        .iter()
        .map(|(name, value)| (name.as_str(), value.get()))
        .collect();
    assert_eq!(
        found,
        [
            ("api_key", r#""sk-probe""#),
            ("api_base", r#""http://search.test""#),
            ("max_results", "3"),
        ]
    );
    let bare = SearchToolEntry {
        litellm_params: serde_json::from_str("{}").unwrap(),
        ..tool
    };
    assert!(search_tool_config(&bare).unwrap().litellm_params.is_empty());
}

#[rstest]
#[case::anthropic("anthropic", "anything", true)]
#[case::bedrock_claude("bedrock", "anthropic.claude-3-5-sonnet", true)]
#[case::bedrock_converse("bedrock", "converse/anthropic.claude-3-5-sonnet", false)]
#[case::bedrock_platform("bedrock", "claude_platform/sonnet", true)]
#[case::bedrock_mantle_route("bedrock", "mantle/nova", true)]
#[case::bedrock_nova("bedrock", "amazon.nova-pro", false)]
#[case::vertex_claude("vertex_ai", "claude-sonnet-4", true)]
#[case::vertex_gemini("vertex_ai", "gemini-2.5-pro", false)]
#[case::azure_upper("azure_ai", "Claude-Opus", true)]
#[case::mantle("bedrock_mantle", "claude-opus", true)]
#[case::copilot("github_copilot", "claude-sonnet-4", false)]
#[case::host("tencent", "hunyuan", true)]
#[case::registry("cortecs", "llama", true)]
#[case::openai("openai", "gpt-4o-mini", false)]
#[case::unknown("nope", "claude", false)]
fn native_search_follows_the_messages_config(
    #[case] provider: &str,
    #[case] model: &str,
    #[case] native: bool,
) {
    let capabilities = parts("").capabilities;
    assert_eq!(
        capabilities.handles_web_search_natively(model, provider),
        native
    );
}

#[rstest]
#[case::parallel("parallel_ai", true)]
#[case::perplexity("perplexity", false)]
#[case::unknown("nope", false)]
fn only_parallel_ai_takes_rich_search_input(#[case] provider: &str, #[case] rich: bool) {
    let capabilities: NativeSearch = parts("").capabilities;
    assert_eq!(capabilities.supports_rich_search_input(provider), rich);
}

#[tokio::test]
async fn the_reload_port_swaps_the_entry_and_keeps_the_others() {
    let config = loaded("litellm_settings:\n  callbacks: [code_interpreter_interception]\n");
    let state = state_for(&config);
    let slot = Slot::default();
    slot.install(&config, &state.shared).unwrap();
    let registration = WebsearchRegistration {
        slot,
        parts: SearchParts::new(&config, &state.shared),
    };
    assert!(!registration.is_registered());
    let openai_only = Settings {
        enabled_providers: vec!["openai".to_owned()],
        search_tool_name: None,
        max_agentic_loops: None,
    };
    registration.apply(Some(&Settings::default()));
    registration.apply(Some(&openai_only));
    assert!(registration.is_registered());
    let list = registration.slot.snapshot().unwrap();
    assert_eq!(
        list.names(),
        ["code_interpreter_interception", "websearch_interception"]
    );
    let hook = list.pre_request_hooks().pop().unwrap();
    let mut kwargs = request(&messages_kwargs("openai"));
    let outcome = hook.pre_request(MODEL, &[], &mut kwargs).await.unwrap();
    assert!(outcome.is_some());
    registration.apply(None);
    assert!(!registration.is_registered());
    assert_eq!(
        registration.slot.snapshot().unwrap().names(),
        ["code_interpreter_interception"]
    );
}

#[rstest]
#[case::responses(Some(CallType::Responses))]
#[case::async_responses(Some(CallType::Aresponses))]
#[tokio::test]
async fn the_deployment_view_converts_the_responses_tool(#[case] call_type: Option<CallType>) {
    let hook = built(ENABLED).deployment.unwrap();
    let mut kwargs = request(
        r#"{"model": "gpt-4o-mini", "custom_llm_provider": "openai", "tools": [{"type": "web_search_preview"}]}"#,
    );
    let outcome = hook
        .pre_call_deployment_hook(&mut kwargs, call_type)
        .await
        .unwrap();
    let value = serde_json::to_value(&outcome).unwrap();
    assert_eq!(
        value.pointer("/tools/0/name"),
        Some(&json!("litellm_web_search"))
    );
    assert_eq!(value.pointer("/tools/0/function"), None);
}

#[tokio::test]
async fn the_agentic_plan_puts_the_thinking_blocks_before_the_tool_call() {
    let searches = Arc::new(RecordedSearches::default());
    let plan = planned(&searches, THINKING_CALL, ANTHROPIC_TOOLS, &map("{}"), None).await;
    let value = serde_json::to_value(plan).unwrap();
    assert_eq!(
        value.pointer("/request_patch/messages/1/content/0"),
        Some(&json!({"type": "thinking", "thinking": "look it up", "signature": "sig-1"}))
    );
    assert_eq!(
        value.pointer("/request_patch/messages/1/content/1/type"),
        Some(&json!("tool_use"))
    );
}

#[tokio::test]
async fn the_agentic_plan_takes_the_follow_up_model_from_the_loop_params() {
    let searches = Arc::new(RecordedSearches::default());
    let logging = AgenticLogging {
        call_id: Some("call-1".to_owned()),
        agentic_loop_params: Some(map(LOOP_PARAMS)),
    };
    let plan = planned(
        &searches,
        ANTHROPIC_CALL,
        ANTHROPIC_TOOLS,
        &map("{}"),
        Some(&logging),
    )
    .await;
    assert_eq!(
        plan.request_patch.and_then(|patch| patch.model).as_deref(),
        Some("anthropic/claude-sonnet-4-20250514")
    );
}

#[tokio::test]
async fn the_search_goes_to_the_tool_the_params_name() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        SECOND_TOOL_ANSWER,
    );
    let served = serve(answer, Duration::ZERO).unwrap();
    let source = format!("{TWO_TOOLS}      api_base: http://{}\n", served.address);
    let search = built(&source).search.unwrap();
    let messages: Vec<Json> = serde_json::from_str(ONE_MESSAGE).unwrap();
    let tools: Vec<Json> = serde_json::from_str(NATIVE_TOOL).unwrap();
    let kwargs = IndexMap::new();
    let answered = search
        .try_short_circuit_search(&SearchRequest {
            model: "gpt-4o-mini",
            messages: &messages,
            tools: Some(tools.as_slice()),
            provider: Some("openai"),
            kwargs: &kwargs,
        })
        .await
        .unwrap()
        .unwrap();
    let seen = served.finish().unwrap();
    assert!(seen.line.starts_with("POST /search "));
    assert!(seen.head.to_lowercase().contains("bearer second-key"));
    assert!(seen.body.contains(QUERY));
    let value = serde_json::to_value(&answered).unwrap();
    assert!(
        value
            .pointer("/content/2/text")
            .and_then(ResponseJson::as_str)
            .is_some_and(|text| text.contains("Sunny from the second tool."))
    );
}
