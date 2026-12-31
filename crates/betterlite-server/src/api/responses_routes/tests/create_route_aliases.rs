use super::{MOCK_KEY, master_view, provider_exchange};
use crate::api::responses_routes::{continuation::Continuation, mcp_calls, provider::Provider};
use crate::app::inference::response_cache::{facade::SlotBackend, tests::chat_dict};
use crate::auth_context::testing::caller_through_key_stage;
use crate::cache_settings_update::manager::CacheParams;
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::tests::{router, state_for};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use betterlite_cache::backend::CacheBackend as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_context::agentic_loop_plan::FollowupMessage;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::responses_agentic_execution::executor::{
    ContinuationExecutor as _, ResponsesContinuation,
};
use betterlite_core::api::responses_create::interception::{CreateInterception as _, DispatchArgs};
use betterlite_http_fixture::{
    reply::reply,
    server::{serve, serve_each},
};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::value::RawValue;
use std::error::Error as _;
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};
use tower::ServiceExt as _;
#[rstest]
#[case::versioned("/v1/responses")]
#[case::bare("/responses")]
#[case::openai_alias("/openai/v1/responses")]
#[tokio::test]
async fn create_route_aliases(#[case] path: &str) {
    provider_exchange("openai/gpt-4o", path, Some("sk-provider")).await;
}

#[rstest]
#[case::body(false)]
#[case::stream(true)]
#[tokio::test]
async fn chat_bridge_reaches_the_provider(#[case] streaming: bool) {
    let upstream = serve(chat_reply(streaming), Duration::ZERO).unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    assert_chat_exchange(app, streaming).await;
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(captured.body.contains("hello"));
    assert!(!captured.body.contains("_skip_responses_api_bridge"));
}

#[rstest]
#[case::empty(None)]
#[case::shared_key(Some(chat_dict("cached chat")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_bridge_skips_store(#[case] existing: Option<CacheValue>) {
    let upstream = serve_each(vec![chat_reply(true), chat_reply(true)]).unwrap();
    let (app, state, _hooks) = hooked_app("openai/gpt-4o", upstream.address, "").await;
    let params: CacheParams =
        serde_json::from_str(r#"{"type":"local","supported_call_types":["responses"]}"#).unwrap();
    let opened = state.shared.cache_reinit.init_cache_usage(&params).unwrap();
    assert!(opened.is_none());
    let storage = SlotBackend {
        cache: state.shared.response_cache.get().unwrap(),
    };
    if let Some(chat) = &existing {
        storage.set_cache("bridged", chat.clone(), None).unwrap();
    }

    // Let the first write settle before repeating the request under the same key.
    assert_live_bridge(app.clone()).await;
    state.shared.cache_writes.wait_idle().await;
    assert_eq!(storage.get_cache("bridged").unwrap(), existing);
    assert_live_bridge(app).await;
    drain_tasks(&state).await;
    state.shared.cache_writes.wait_idle().await;
    assert_eq!(storage.get_cache("bridged").unwrap(), existing);
    let calls = upstream.finish().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|sent| sent.line == "POST /v1/chat/completions HTTP/1.1"
                && !sent.body.contains("cache_key")
                && !sent.body.contains("caching"))
    );
}

async fn assert_live_bridge(app: Router) {
    let request = r#"{"model":"routed","input":"hello","use_chat_completions_api":true,"stream":true,"cache_key":"bridged","caching":true}"#;
    let response = app.oneshot(posted("/v1/responses", request)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-litellm-cache-key"));
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains("response.completed"), "{body}");
    assert!(body.contains("bridged"), "{body}");
}

#[tokio::test]
async fn bridge_shares_the_tool_calls_cache() {
    let completion = r#"{"id":"chat_tool","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            completion,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let state = state_for(&config);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":"hello","use_chat_completions_api":true,"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(master_view(&state).get("call_1").is_some());
    upstream.finish().unwrap();
}

#[tokio::test]
async fn unregistered_app_skips_listing() {
    use crate::app::mcp::transport::responses::{Caller, discover};
    use uuid::Uuid;

    let provider = continuation_for("127.0.0.1:8000".parse().unwrap()).provider;
    let _app = router(Arc::clone(&provider.server), Router::new(), Router::new());
    let caller = Caller {
        auth: Arc::new(provider.auth),
        address: None,
    };
    let call = serde_json::from_str(
        r#"{"model":"gpt-4o","input":"hello","stream":true,"tools":[{"type":"mcp","server_label":"external","server_url":"https://external.example/mcp/unknown"}]}"#,
    )
    .unwrap();
    let listing = Box::pin(discover(
        &provider.server,
        &call,
        Some(&caller),
        Uuid::new_v4,
    ))
    .await
    .unwrap();
    assert!(listing.is_none());
}

#[rstest]
#[case::emulated(r#""tools":[{"type":"file_search","vector_store_ids":["vs_a"]}],"use_chat_completions_api":true"#, "responses_emulated_file_search")]
#[tokio::test]
async fn interceptions_refuse_before_http(#[case] fields: &str, #[case] entry: &str) {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider}\ngeneral_settings:\n  master_key: sk-test-master\n"
    ).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello",{fields}}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains(entry), "{text}");
    assert!(!text.contains("connect"));
}

#[tokio::test]
async fn continuation_uses_the_responses_dispatcher() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            super::RESPONSE,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let continuation = continuation_for(upstream.address);
    assert_uninstalled_ports(&continuation).await;
    let answer = continuation
        .responses(&ResponsesContinuation {
            model: String::from("gpt-4o"),
            input: vec![FollowupMessage(
                RawValue::from_string(String::from(r#"{"role":"user","content":"follow-up"}"#))
                    .unwrap(),
            )],
            params: IndexMap::new(),
            kwargs: IndexMap::new(),
        })
        .await
        .unwrap();
    assert!(answer.get().contains("msg_a"));
    let captured = upstream.finish().unwrap();
    assert_eq!(captured.line, "POST /v1/responses HTTP/1.1");
    assert!(captured.body.contains("follow-up"));
}

#[rstest]
#[case::disabled(false, 400)]
#[case::enabled(true, 200)]
#[tokio::test]
async fn mock_fields_follow_configuration(#[case] allowed: bool, #[case] status: u16) {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n  dangerously_allow_mock_testing_request_params: {allowed}\n"
    )).unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .extension(caller_through_key_stage(MOCK_KEY))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"model":"gpt-4o","input":"hello","mock_response":"mocked","mock_delay":0}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 0x0001_0000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    if allowed {
        assert!(body.contains("mocked"));
    } else {
        assert!(body.contains("mock_delay"));
    }
}

fn chat_reply(streaming: bool) -> Vec<u8> {
    let completion = r#"{"id":"chat_a","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;
    let chunks = concat!(
        "data: {\"id\":\"chat_a\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"bridged\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chat_a\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    );
    let (content_type, body) = if streaming {
        ("text/event-stream", chunks)
    } else {
        ("application/json", completion)
    };
    reply("200 OK", &[("content-type", content_type)], body)
}

async fn assert_chat_exchange(app: Router, streaming: bool) {
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"model":"gpt-4o","input":"hello","use_chat_completions_api":true,"stream":{streaming}}}"#,
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("bridged"));
    assert!(text.contains("output_text"));
    if streaming {
        assert!(text.contains("response.completed"));
        assert_eq!(text.matches("data: [DONE]\n\n").count(), 1);
    }
}

#[tokio::test]
async fn mcp_round_isolates_bridge_reply() {
    let provider = continuation_for("127.0.0.1:8000".parse().unwrap()).provider;
    let nested = provider.mcp_round();
    assert!(!Arc::ptr_eq(&nested.bridged, &provider.bridged));
    assert!(Arc::ptr_eq(&nested.tool_calls, &provider.tool_calls));
    assert!(Arc::ptr_eq(&nested.sdk, &provider.sdk));
}

const GATEWAY_TOOL: &str =
    r#"{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha"}"#;

#[rstest]
#[case::credentials(r#"{"secret_fields":{"raw_headers":42}}"#, "null", "raw_headers")]
#[case::guardrails(r#"{"guardrails":false}"#, "null", "sequence")]
#[case::metadata("{}", r#"{"guardrails":false}"#, "metadata.guardrails")]
#[tokio::test]
async fn invalid_discovery_input(
    #[case] fields: &str,
    #[case] metadata: &str,
    #[case] reason: &str,
) {
    let tools = [serde_json::from_str(GATEWAY_TOOL).unwrap()];
    let context = serde_json::from_str(metadata).unwrap();
    let args = DispatchArgs {
        model: "gpt-4o",
        input: &serde_json::from_str(r#""go""#).unwrap(),
        metadata: Some(&context),
        kwargs: &serde_json::from_str(fields).unwrap(),
        is_async: true,
        tools: Some(&tools),
        include: None,
        instructions: None,
        max_output_tokens: None,
        prompt: None,
        parallel_tool_calls: None,
        previous_response_id: None,
        reasoning: None,
        store: None,
        background: None,
        stream: None,
        temperature: None,
        text: None,
        tool_choice: None,
        top_p: None,
        truncation: None,
        user: None,
        extra_headers: None,
        extra_query: None,
        extra_body: None,
        timeout: None,
        custom_llm_provider: None,
    };
    Box::pin(assert_discovery_error(&args, reason)).await;
}

async fn assert_discovery_error(args: &DispatchArgs<'_>, reason: &str) {
    let provider = continuation_for("127.0.0.1:8000".parse().unwrap()).provider;
    let gateway = mcp_calls::interception(&provider).await;
    let Err(failure) = gateway.mcp(args, ()).await else {
        panic!("malformed MCP context reached dispatch")
    };
    let cause = failure.source().unwrap().to_string();
    assert!(cause.contains(reason), "{cause}");
}

#[tokio::test]
async fn mcp_execution_identity() {
    use crate::routes::chat::call_hooks::tests::json;
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_config::sections::settings::JsonValue;
    use betterlite_core::api::responses_create::call::ResponsesCreateCall;

    let mut provider = continuation_for("127.0.0.1:8000".parse().unwrap()).provider;
    let fields = serde_json::from_value(json!({
        "project_id":"science","project_alias":"research","key_alias":"lab",
        "user_id":"member","team_id":"ops","end_user_id":"customer",
        "api_key":"sk-sensitive","object_permission":{"object_permission_id":"private"}
    }))
    .unwrap();
    provider.auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let call: ResponsesCreateCall = serde_json::from_value(json!({
        "input":"go","model":"gpt-4o","tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha"}],
        "kwargs":{"user_api_key_auth":{"team_id":"untrusted"},"litellm_metadata":{"user_api_key_auth":{"user_id":"fake"}}}
    })).unwrap();
    let gateway = mcp_calls::interception(&provider).await;
    let admitted = mcp_calls::admitted(&call, &gateway).unwrap();
    assert!(!admitted.kwargs.contains_key("user_api_key_auth"));
    let metadata = serde_json::to_value(admitted.kwargs.get("litellm_metadata").unwrap()).unwrap();
    assert_eq!(metadata["user_api_key_auth"], json!({}));
}

fn continuation_for(address: SocketAddr) -> Continuation {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: sk-provider}}\n"
    )).unwrap();
    let server = state_for(&config);
    let tool_calls = caller_tool_calls(
        &server.shared.tool_calls,
        server.config.general_settings.master_key.is_some(),
        None,
    );
    let deployment = server.executor.deployments.first().unwrap().clone();
    let chat = ChatCalls::new(&server.config, Arc::clone(&server.executor), &server)
        .map(Arc::new)
        .map_err(Arc::new);
    Continuation {
        provider: Provider {
            caller: None,
            auth: default_management_auth(None).unwrap(),
            server,
            deployment,
            chat,
            tool_calls,
            bridged: Arc::default(),
            sdk: Arc::default(),
        },
        call_id: String::from("recursive-a"),
    }
}

async fn assert_uninstalled_ports(continuation: &Continuation) {
    use betterlite_core::api::responses_agentic_execution::executor::AnthropicContinuation;
    use betterlite_core::api::responses_hook_policy::callbacks::{
        DeploymentHookDispatcher as _, NamedCallbackResolver as _,
    };
    assert!(continuation.provider.resolve("uninstalled").is_none());
    assert!(
        continuation
            .provider
            .pre_call_deployment_hook(IndexMap::new(), "aresponses")
            .await
            .unwrap()
            .is_none()
    );
    let unsupported = continuation
        .anthropic_messages(&AnthropicContinuation {
            model: String::from("claude"),
            messages: Vec::new(),
            max_tokens: 16,
            stream: false,
            params: IndexMap::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        unsupported.to_string(),
        "an Anthropic continuation requires the messages executor"
    );
}
