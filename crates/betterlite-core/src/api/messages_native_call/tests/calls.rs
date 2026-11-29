use betterlite_anthropic::params::DEFAULT_MAX_TOKENS;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use rstest::rstest;

use super::super::error::{MessagesNativeCallError, NativeMessagesFailure};
use super::super::records::{
    BehaviorSettings, CallSettings, MessagesDispatch, MessagesNativeCallInput,
    MessagesNativeCallResult, MessagesNativeRequest,
};
use super::support::{CacheReplacement, Harness, call_input, chat, held, json, map, request};
use super::{field, input_from_json, list, object, request_json, text, token_count};
use crate::api::messages_options::error::MessagesOptionsError;

const REPLAYED_MESSAGES: &str = r#"[
    {"role":"user","content":[{"type":"text","text":"  "},{"type":"text","text":"hi"}]},
    {"role":"assistant","content":[{"type":"tool_use","id":"tool.u/1","name":"search","input":{}}]},
    {"role":"user","content":[
        {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"rust"}},
        {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"Example","snippet":"Snippet"}]}
    ]}
]"#;

const LOOKUP_TOOL: &str = r#"{"name":"lookup","input_schema":{"type":"object"}}"#;

fn replayed_messages() -> Vec<Json> {
    let Json::List(messages) = json(REPLAYED_MESSAGES) else {
        panic!("the fixture is a list")
    };
    messages
}

// Every declared argument and optional field set, with a block carrying LiteLLM's own provider_specific_fields
fn full_request() -> MessagesNativeRequest {
    let mut body = request("claude-sonnet-4-5");
    body.messages = vec![json(
        r#"{"role":"user","content":[{"type":"text","text":"hi","provider_specific_fields":{"origin":"litellm"}}]}"#,
    )];
    body.metadata = Some(json(r#"{"user_id":"u-1"}"#));
    body.stop_sequences = Some(vec![String::from("END")]);
    body.system = Some(json(r#""be brief""#));
    body.temperature = Some(0.2_f64);
    body.thinking = Some(json(r#"{"type":"enabled","budget_tokens":1024}"#));
    body.tool_choice = Some(json(r#"{"type":"auto"}"#));
    body.tools = Some(vec![json(LOOKUP_TOOL)]);
    body.top_k = Some(5);
    body.top_p = Some(0.9_f64);
    body.container = Some(json(r#"{"skills":[]}"#));
    body.stream = true;
    body
}

fn native_input() -> MessagesNativeCallInput {
    let mut input = call_input(full_request());
    input.forwarded = map(
        r#"{"context_management":{"edits":[]},"drop_params":true,"is_async":true,"_skip_mcp_handler":true}"#,
    );
    input
}

#[tokio::test]
async fn a_mock_response_short_circuits_before_any_branch() {
    let mut harness = Harness::native("claude-sonnet-4-5", "anthropic");
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"hello"}"#);
    let outcome = harness.run(&input).await.expect("the mock answers");
    let MessagesNativeCallResult::Mock(message) = outcome else {
        panic!("the mock answers before MCP or any config selection")
    };
    assert_eq!(message.content.first().expect("one block").text, "hello");
    assert_eq!(message.id, "msg_013Zva2CMHLNnXjNJJKqJ2EF");
    assert_eq!(message.model, "claude-sonnet-4-20250514");
    assert!(held(&harness.port.calls).is_empty());
    assert!(held(&harness.selector.asked).is_empty());
    assert_eq!(
        held(&harness.resolution.lookups).len(),
        1,
        "the provider is resolved before the mock answers"
    );
}

#[tokio::test]
async fn an_empty_mock_response_does_not_mock() {
    let mut harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"","is_async":true}"#);
    let outcome = harness.run(&input).await.expect("the call routes");
    let MessagesDispatch::Mcp(expansion) = outcome else {
        panic!("an empty mock_response leaves the MCP expansion in charge")
    };
    assert_eq!(expansion.call.model, "claude-sonnet-4-5");
    assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
    assert!(expansion.call.is_async);
    assert_eq!(
        expansion.call.kwargs.get("mock_response"),
        Some(&Json::Text(String::new())),
        "an empty mock_response is not a mock and stays a caller extra"
    );
}

#[tokio::test]
async fn a_non_string_mock_response_does_not_mock() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":7}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "claude-sonnet-4-5");
}

#[tokio::test]
async fn a_mock_response_naming_a_litellm_error_raises_it() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":"litellm.RateLimitError"}"#);
    let error = harness
        .run(&input)
        .await
        .err()
        .expect("the mock error fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Options(MessagesOptionsError::MockRateLimit { .. })
    ));
}

#[tokio::test]
async fn mcp_expansion_runs_before_config_selection() {
    let mut harness = Harness::native("claude-sonnet-4-5", "anthropic");
    harness.mcp.expands = true;
    let mut body = request("anthropic/claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"is_async":true}"#);
    let outcome = harness.run(&input).await.expect("the call expands");
    let MessagesNativeCallResult::Mcp(expansion) = outcome else {
        panic!("tools with a gateway reference expand first")
    };
    assert_eq!(
        expansion.call.model, "claude-sonnet-4-5",
        "the MCP loop receives the resolved id"
    );
    assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
    assert!(expansion.call.is_async);
    assert!(held(&harness.selector.asked).is_empty());
    assert!(held(&harness.bridges.asked).is_empty());
    assert!(held(&harness.port.calls).is_empty());
}

#[tokio::test]
async fn the_mcp_handler_is_skipped_when_asked() {
    let mut harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_skip_mcp_handler":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "claude-sonnet-4-5");
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);
}

#[tokio::test]
async fn tools_the_gateway_will_not_expand_stay_off_the_mcp_path() {
    let mut harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    harness.mcp.expands = true;
    let untooled = chat(
        harness
            .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(untooled.model, "claude-sonnet-4-5");

    let unexpanding = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let unexpanded = chat(
        unexpanding
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(unexpanded.model, "claude-sonnet-4-5");
}

#[tokio::test]
async fn sanitizing_runs_unless_the_caller_presanitized() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.messages = replayed_messages();
    body.presanitized = false;
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    let sanitized = call.messages;
    assert_eq!(sanitized.len(), 3);
    let first = list(field(
        sanitized.first().expect("the first message"),
        "content",
    ));
    assert_eq!(first.len(), 1, "the empty text block is dropped");
    assert_eq!(text(field(first.first().expect("one block"), "text")), "hi");
    let assistant = list(field(
        sanitized.get(1).expect("the second message"),
        "content",
    ));
    assert_eq!(
        text(field(assistant.first().expect("one block"), "id")),
        "tool_u_1"
    );
    let third = list(field(
        sanitized.get(2).expect("the third message"),
        "content",
    ));
    assert_eq!(third.len(), 1, "the replayed search blocks flatten");
    assert!(
        text(field(third.first().expect("one block"), "text"))
            .starts_with("Web search results for 'rust':")
    );
}

#[tokio::test]
async fn a_presanitized_request_is_sent_unchanged() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.messages = replayed_messages();
    body.presanitized = true;
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.messages, replayed_messages());
}

#[tokio::test]
async fn the_presanitized_marker_key_is_popped() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.messages = replayed_messages();
    body.presanitized = false;
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_litellm_messages_presanitized":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.messages, replayed_messages());
    assert_eq!(
        call.kwargs.get("_litellm_messages_presanitized"),
        None,
        "the control key never reaches a provider or a bridge"
    );
}

#[tokio::test]
async fn the_bridges_receive_the_callers_api_base() {
    let harness = Harness::resolved_with_base(
        "claude-sonnet-4-5",
        "anthropic",
        Some("https://provider.internal"),
    );
    let mut body = request("claude-sonnet-4-5");
    body.api_base = Some(String::from("https://caller.example"));
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(
        call.api_base.as_deref(),
        Some("https://caller.example"),
        "the bridge sends to the caller's base, not the provider's resolved one"
    );
}

#[tokio::test]
async fn the_chat_bridge_keeps_the_replayed_signature() {
    let harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.messages = vec![json(
        r#"{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"lookup","input":{},"provider_specific_fields":{"signature":"sig-1"}}]}"#,
    )];
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    let message = call.messages.first().expect("the bridged message");
    let block = list(field(message, "content"))
        .first()
        .expect("the tool block");
    assert_eq!(
        object(block).get("provider_specific_fields"),
        Some(&json(r#"{"signature":"sig-1"}"#)),
        "the chat adapter reads the replayed signature from the caller's block"
    );
}

#[tokio::test]
async fn the_cache_hook_sees_the_request_and_its_answer_is_used() {
    let mut harness = Harness::resolved("claude-sonnet-4-5", "anthropic");
    let rewritten = json(r#"{"role":"user","content":"rewritten"}"#);
    harness.hook.replacement = Some(CacheReplacement {
        messages: Some(vec![rewritten.clone()]),
        system: Some(json(r#""replaced system""#)),
    });
    let mut body = request("claude-sonnet-4-5");
    body.system = Some(json(r#""caller system""#));
    body.tools = Some(vec![json(r#"{"name":"lookup","input_schema":{}}"#)]);
    body.api_base = Some(String::from("https://caller.example"));
    body.custom_llm_provider = Some(String::from("anthropic"));
    let mut input = call_input(body);
    input.forwarded =
        map(r#"{"is_async":true,"_skip_mcp_handler":true,"cache_control_injection_points":[]}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    let seen = held(&harness.hook.requests)
        .first()
        .expect("the hook ran")
        .clone();
    assert_eq!(seen.model, "claude-sonnet-4-5");
    assert_eq!(seen.custom_llm_provider.as_deref(), Some("anthropic"));
    assert_eq!(seen.api_base.as_deref(), Some("https://caller.example"));
    assert_eq!(
        seen.tools,
        Some(vec![json(r#"{"name":"lookup","input_schema":{}}"#)])
    );
    assert_eq!(
        seen.kwargs.get("is_async"),
        Some(&Json::Bool(true)),
        "the internal flags are popped after the hook, not before it"
    );
    assert_eq!(call.messages, vec![rewritten]);
    assert_eq!(call.system, Some(json(r#""replaced system""#)));
    assert_eq!(call.kwargs.get("is_async"), None);
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);
    let points = call.kwargs.get("cache_control_injection_points");
    assert_eq!(points, Some(&json("[]")));
}

#[tokio::test]
async fn the_native_call_forms_the_anthropic_parameters() {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let _outcome = harness
        .run(&native_input())
        .await
        .expect("the native call runs");
    let optional = harness.recorded().optional;
    assert_eq!(optional.get("max_tokens"), Some(&token_count(32)));
    assert_eq!(
        optional.get("metadata"),
        Some(&json(r#"{"user_id":"u-1"}"#))
    );
    assert_eq!(optional.get("stop_sequences"), Some(&json(r#"["END"]"#)));
    assert_eq!(optional.get("system"), Some(&json(r#""be brief""#)));
    assert_eq!(optional.get("temperature"), Some(&json("0.2")));
    assert_eq!(
        optional.get("thinking"),
        Some(&json(r#"{"type":"enabled","budget_tokens":1024}"#))
    );
}

#[tokio::test]
async fn the_native_call_keeps_the_caller_extras_and_pops_the_internal_flags() {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let _outcome = harness
        .run(&native_input())
        .await
        .expect("the native call runs");
    let recorded = harness.recorded();
    assert!(recorded.flags.stream);
    assert!(recorded.flags.is_async);
    assert!(!recorded.credentials.api_key);
    assert!(!recorded.credentials.client);
    assert_eq!(recorded.kwargs.get("is_async"), None);
    assert_eq!(recorded.kwargs.get("_skip_mcp_handler"), None);
    assert_eq!(
        recorded.kwargs.get("drop_params"),
        Some(&Json::Bool(true)),
        "the caller's extras still reach the base handler's kwargs"
    );
    assert_eq!(recorded.optional.get("is_async"), None);
    assert_eq!(recorded.optional.get("drop_params"), None);
    assert_eq!(recorded.optional.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(
        recorded.optional.get("context_management"),
        Some(&json(r#"{"edits":[]}"#))
    );
}

#[tokio::test]
async fn the_native_call_passes_the_tool_settings() {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let _outcome = harness
        .run(&native_input())
        .await
        .expect("the native call runs");
    let optional = harness.recorded().optional;
    assert_eq!(
        optional.get("tools"),
        Some(&Json::List(vec![json(LOOKUP_TOOL)]))
    );
    assert_eq!(
        optional.get("tool_choice"),
        Some(&json(r#"{"type":"auto"}"#))
    );
    assert_eq!(optional.get("top_k"), Some(&token_count(5)));
    assert_eq!(optional.get("top_p"), Some(&json("0.9")));
    assert_eq!(optional.get("container"), Some(&json(r#"{"skills":[]}"#)));
}

#[tokio::test]
async fn the_native_call_strips_provider_specific_fields() {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let _outcome = harness
        .run(&native_input())
        .await
        .expect("the native call runs");
    let recorded = harness.recorded();
    let message = recorded.messages.first().expect("the native message");
    let block = list(field(message, "content"))
        .first()
        .expect("the text block");
    assert!(
        !object(block).contains_key("provider_specific_fields"),
        "LiteLLM's own block keys are stripped before the provider call"
    );
    assert_eq!(text(field(block, "text")), "hi");
}

#[tokio::test]
async fn the_native_call_uses_the_resolved_model() {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let outcome = harness
        .run(&call_input(request("anthropic/claude-sonnet-4-5")))
        .await
        .expect("the native call runs");
    let MessagesNativeCallResult::Native(_) = outcome else {
        panic!("the selected provider takes the native path")
    };
    assert_eq!(
        harness.recorded().model,
        "claude-sonnet-4-5",
        "the provider receives the resolved id"
    );
    assert_eq!(
        held(&harness.selector.asked).as_slice(),
        &[("anthropic".to_owned(), "claude-sonnet-4-5".to_owned())],
        "the config selector is asked with the resolved id"
    );
}

#[rstest]
#[case::enabled_rewrites(
    true,
    Some(r#"{"type":"enabled","budget_tokens":1024}"#),
    Some(r#"{"type":"enabled","budget_tokens":1024,"display":"summarized"}"#)
)]
#[case::disabled_left_alone(true, Some(r#"{"type":"disabled"}"#), Some(r#"{"type":"disabled"}"#))]
#[case::setting_off(false, Some(r#"{"type":"enabled"}"#), Some(r#"{"type":"enabled"}"#))]
#[case::absent(true, None, None)]
#[case::not_an_object(true, Some(r#""enabled""#), Some(r#""enabled""#))]
#[tokio::test]
async fn auto_summary_rewrites_only_live_thinking(
    #[case] enabled: bool,
    #[case] thinking: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let harness = Harness::native("claude-sonnet-4-5", "anthropic");
    let mut body = request("claude-sonnet-4-5");
    body.thinking = thinking.map(json);
    let mut input = call_input(body);
    input.settings = CallSettings {
        default_max_tokens: DEFAULT_MAX_TOKENS,
        use_chat_completions_url: false,
        behavior: BehaviorSettings {
            reasoning_auto_summary: enabled,
            drop_params: false,
        },
    };
    let _outcome = harness.run(&input).await.expect("the native call runs");
    let optional = harness.recorded().optional;
    match expected {
        Some(raw) => assert_eq!(optional.get("thinking"), Some(&json(raw))),
        None => assert_eq!(optional.get("thinking"), None),
    }
}

#[tokio::test]
async fn a_native_failure_is_returned_as_the_provider_error() {
    let failure = NativeMessagesFailure {
        class: String::from("RateLimitError"),
        message: String::from("slow down"),
        status: Some(429),
        kind: None,
        param: None,
        code: None,
    };
    let mut harness = Harness::native("claude-sonnet-4-5", "anthropic");
    harness.port.failure = Some(failure.clone());
    let error = harness
        .run(&call_input(request("claude-sonnet-4-5")))
        .await
        .err()
        .expect("the provider failure surfaces");
    assert_eq!(error.to_string(), "slow down");
    let MessagesNativeCallError::Native(seen) = &error else {
        panic!("the native failure keeps the provider's own fields")
    };
    assert_eq!(seen.as_ref(), &failure);
}

#[tokio::test]
async fn an_unresolvable_model_is_a_resolution_error() {
    let mut harness = Harness::native("claude-sonnet-4-5", "anthropic");
    harness.resolution.target = None;
    let error = harness
        .run(&call_input(request("claude-sonnet-4-5")))
        .await
        .err()
        .expect("an unset provider lookup fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Resolution(ResolutionError::MissingProvider { .. })
    ));
    assert!(held(&harness.port.calls).is_empty());
}
