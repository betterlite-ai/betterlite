use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use rstest::rstest;

use super::super::error::{MessagesNativeCallError, NativeMessagesFailure};
use super::super::records::{
    BehaviorSettings, CallSettings, MessagesDispatch, MessagesNativeCallResult,
};
use super::support::{
    CacheReplacement, CallFlags, Credentials, FakeConfig, Harness, call_input, chat, json, map,
    request, target,
};
use super::{field, input_from_json, list, object, request_json, text, token_count};
use crate::api::messages_options::error::MessagesOptionsError;

#[tokio::test]
async fn a_mock_response_short_circuits_before_any_branch() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"hello"}"#);
    match harness.run(&input).await.expect("the mock answers") {
        MessagesNativeCallResult::Mock(message) => {
            assert_eq!(message.content.first().expect("one block").text, "hello");
            assert_eq!(message.id, "msg_013Zva2CMHLNnXjNJJKqJ2EF");
            assert_eq!(message.model, "claude-sonnet-4-20250514");
        }
        _other => panic!("the mock answers before MCP or any config selection"),
    }
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
    assert!(
        harness
            .selector
            .asked
            .lock()
            .expect("the selector lock")
            .is_empty()
    );
    assert_eq!(
        harness
            .resolution
            .lookups
            .lock()
            .expect("the lookup lock")
            .len(),
        1,
        "the provider is resolved before the mock answers"
    );
}

#[tokio::test]
async fn an_empty_or_non_string_mock_response_does_not_mock() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"mock_response":"","is_async":true}"#);
    match harness.run(&input).await.expect("the call routes") {
        MessagesDispatch::Mcp(expansion) => {
            assert_eq!(expansion.call.model, "claude-sonnet-4-5");
            assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
            assert!(expansion.call.is_async);
            assert_eq!(
                expansion.call.kwargs.get("mock_response"),
                Some(&Json::Text(String::new())),
                "an empty mock_response is not a mock and stays a caller extra"
            );
        }
        _other => panic!("an empty mock_response leaves the MCP expansion in charge"),
    }

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":7}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.model, "claude-sonnet-4-5");

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut input = call_input(request("claude-sonnet-4-5"));
    input.forwarded = map(r#"{"mock_response":"litellm.RateLimitError"}"#);
    let error = harness
        .run(&input)
        .await
        .expect_err("the mock error fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Options(MessagesOptionsError::MockRateLimit { .. })
    ));
}

#[tokio::test]
async fn mcp_expansion_runs_before_config_selection() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.mcp.expands = true;
    let mut body = request("anthropic/claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    body.container = Some(json(r#"{"skills":[]}"#));
    let mut input = call_input(body);
    input.forwarded = map(r#"{"is_async":true}"#);
    match harness.run(&input).await.expect("the call expands") {
        MessagesNativeCallResult::Mcp(expansion) => {
            assert_eq!(
                expansion.call.model, "claude-sonnet-4-5",
                "the MCP loop receives the resolved id"
            );
            assert_eq!(expansion.container, Some(json(r#"{"skills":[]}"#)));
            assert!(expansion.call.is_async);
        }
        _other => panic!("tools with a gateway reference expand first"),
    }
    assert!(
        harness
            .selector
            .asked
            .lock()
            .expect("the selector lock")
            .is_empty()
    );
    assert!(
        harness
            .bridges
            .asked
            .lock()
            .expect("the bridge lock")
            .is_empty()
    );
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
}

#[tokio::test]
async fn the_mcp_handler_is_skipped_when_asked_or_unneeded() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_skip_mcp_handler":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.mcp.expands = true;
    let call = chat(
        harness
            .run(&input_from_json(&request_json("claude-sonnet-4-5"), "{}"))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.tools = Some(vec![json(
        r#"{"type":"web_search_20250305","name":"web_search"}"#,
    )]);
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.model, "claude-sonnet-4-5");
}

#[tokio::test]
async fn sanitizing_runs_unless_the_caller_presanitized() {
    let Json::List(original) = json(
        r#"[
            {"role":"user","content":[{"type":"text","text":"  "},{"type":"text","text":"hi"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"tool.u/1","name":"search","input":{}}]},
            {"role":"user","content":[
                {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"rust"}},
                {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://example.com","title":"Example","snippet":"Snippet"}]}
            ]}
        ]"#,
    ) else {
        panic!("the fixture is a list");
    };

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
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

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
    body.presanitized = true;
    let call = chat(
        harness
            .run(&call_input(body))
            .await
            .expect("the call routes"),
    );
    assert_eq!(call.messages, original);

    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.messages = original.clone();
    body.presanitized = false;
    let mut input = call_input(body);
    input.forwarded = map(r#"{"_litellm_messages_presanitized":true}"#);
    let call = chat(harness.run(&input).await.expect("the call routes"));
    assert_eq!(call.messages, original);
    assert_eq!(
        call.kwargs.get("_litellm_messages_presanitized"),
        None,
        "the control key never reaches a provider or a bridge"
    );
}

#[tokio::test]
async fn the_cache_hook_sees_the_request_and_its_answer_is_used() {
    let mut harness = Harness::default();
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.hook.replacement = Some(CacheReplacement {
        messages: Some(vec![json(r#"{"role":"user","content":"rewritten"}"#)]),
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
    let seen = harness
        .hook
        .requests
        .lock()
        .expect("the hook lock")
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
    assert_eq!(
        call.messages,
        vec![json(r#"{"role":"user","content":"rewritten"}"#)]
    );
    assert_eq!(call.system, Some(json(r#""replaced system""#)));
    assert_eq!(call.kwargs.get("is_async"), None);
    assert_eq!(call.kwargs.get("_skip_mcp_handler"), None);
    assert_eq!(
        call.kwargs.get("cache_control_injection_points"),
        Some(&json("[]"))
    );
}

#[tokio::test]
async fn the_native_call_forms_the_anthropic_parameters() {
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let tool = json(r#"{"name":"lookup","input_schema":{"type":"object"}}"#);
    let mut body = request("claude-sonnet-4-5");
    body.messages = vec![json(
        r#"{"role":"user","content":[{"type":"text","text":"hi","provider_specific_fields":{"origin":"litellm"}}]}"#,
    )];
    body.metadata = Some(json(r#"{"user_id":"u-1"}"#));
    body.stop_sequences = Some(vec![String::from("END")]);
    body.system = Some(json(r#""be brief""#));
    body.temperature = Some(0.2);
    body.thinking = Some(json(r#"{"type":"enabled","budget_tokens":1024}"#));
    body.tool_choice = Some(json(r#"{"type":"auto"}"#));
    body.tools = Some(vec![tool.clone()]);
    body.top_k = Some(5);
    body.top_p = Some(0.9);
    body.container = Some(json(r#"{"skills":[]}"#));
    body.stream = true;
    let mut input = call_input(body);
    input.forwarded = map(
        r#"{"context_management":{"edits":[]},"drop_params":true,"is_async":true,"_skip_mcp_handler":true}"#,
    );
    let _outcome = harness.run(&input).await.expect("the native call runs");
    let recorded = harness.recorded();
    assert_eq!(
        recorded.flags,
        CallFlags {
            stream: true,
            is_async: true
        }
    );
    assert_eq!(
        recorded.credentials,
        Credentials {
            api_key: false,
            client: false
        }
    );
    assert_eq!(recorded.kwargs.get("is_async"), None);
    assert_eq!(recorded.kwargs.get("_skip_mcp_handler"), None);
    assert_eq!(
        recorded.kwargs.get("drop_params"),
        Some(&Json::Bool(true)),
        "the caller's extras still reach the base handler's kwargs"
    );
    let optional = recorded.optional;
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
    assert_eq!(
        optional.get("tool_choice"),
        Some(&json(r#"{"type":"auto"}"#))
    );
    assert_eq!(optional.get("tools"), Some(&Json::List(vec![tool])));
    assert_eq!(optional.get("top_k"), Some(&token_count(5)));
    assert_eq!(optional.get("top_p"), Some(&json("0.9")));
    assert_eq!(optional.get("container"), Some(&json(r#"{"skills":[]}"#)));
    assert_eq!(
        optional.get("context_management"),
        Some(&json(r#"{"edits":[]}"#))
    );
    assert_eq!(optional.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(optional.get("is_async"), None);
    assert_eq!(optional.get("drop_params"), None);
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
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    let mut body = request("claude-sonnet-4-5");
    body.thinking = thinking.map(json);
    let mut input = call_input(body);
    input.settings = CallSettings {
        behavior: BehaviorSettings {
            reasoning_auto_summary: enabled,
            drop_params: false,
        },
        ..CallSettings::default()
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
    let mut harness = Harness::default();
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    harness.resolution.target = Some(target("claude-sonnet-4-5", "anthropic", None));
    harness.port.failure = Some(failure.clone());
    let error = harness
        .run(&call_input(request("claude-sonnet-4-5")))
        .await
        .expect_err("the provider failure surfaces");
    assert_eq!(error.to_string(), "slow down");
    match &error {
        MessagesNativeCallError::Native(seen) => assert_eq!(seen, &failure),
        _other => panic!("the native failure keeps the provider's own fields"),
    }
}

#[tokio::test]
async fn an_unresolvable_model_is_a_resolution_error() {
    let mut harness = Harness::default();
    harness.resolution.target = None;
    harness.selector.config = Some(FakeConfig {
        uses_provider_api_base: false,
    });
    let error = harness
        .run(&call_input(request("claude-sonnet-4-5")))
        .await
        .expect_err("an unset provider lookup fails the call");
    assert!(matches!(
        error,
        MessagesNativeCallError::Resolution(ResolutionError::MissingProvider { .. })
    ));
    assert!(harness.port.calls.lock().expect("the port lock").is_empty());
}
