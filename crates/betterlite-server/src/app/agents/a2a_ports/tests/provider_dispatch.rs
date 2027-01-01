use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use betterlite_a2a::completion_bridge::dispatch::A2AProviderDispatch as _;
use betterlite_a2a::completion_bridge::params::BridgeCall;
use betterlite_a2a::completion_bridge::wire::MessageSendParams;
use betterlite_a2a::provider_selector::A2AProviderConfig;
use betterlite_a2a::watsonx_credentials::token_cache::BoundedTokenCache;
use betterlite_core::agents::json::AgentJson;
use futures_util::StreamExt as _;
use http::StatusCode;
use rstest::rstest;
use tokio::time::Instant;

use super::super::clock::A2aClock;
use super::super::error::A2aProviderError;
use super::super::providers::A2aProviders;
use super::agentcore_runtime::{RPC_ANSWER, RUNTIME_MODEL, RUNTIME_PATH};
use super::{
    CHAT_STREAM, SLOW, TOKEN_ANSWER, agentcore, completion, exchange, only, pooled, respond, texts,
};

const HELLO: &str =
    r#"{"message":{"role":"user","messageId":"m-1","parts":[{"kind":"text","text":"hello"}]}}"#;
const AGENT_TASK: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"id":"task-1","status":{"state":"completed"},"history":[{"role":"agent","messageId":"answer","parts":[{"kind":"text","text":"hello back"}]}]}}"#;
const RUN_TEXT: &str = r#"{"run_id":"run-1","status":"completed","results":"wxo says hi"}"#;
const AGENT_EVENTS: &str = "data: {\"jsonrpc\":\"2.0\",\"id\":\"req-1\",\"result\":{\"kind\":\"task\",\"id\":\"task-1\"}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"req-1\",\"result\":{\"kind\":\"status-update\",\"taskId\":\"task-1\"}}\n\n";
const RUNS_PATH: &str = "/orchestrate/cpd/instances/inst-1/v1/orchestrate/runs";

fn providers() -> A2aProviders {
    A2aProviders {
        http: pooled(),
        agentcore: agentcore(SLOW),
        completion: Arc::new(completion()),
        clock: A2aClock {
            started: Instant::now(),
        },
        tokens: Arc::new(BoundedTokenCache::new(NonZeroUsize::MIN)),
    }
}

fn hello() -> MessageSendParams {
    serde_json::from_str(HELLO).unwrap()
}

fn kinds(events: &[AgentJson]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["result"]["kind"].as_str().unwrap_or_default())
        .collect()
}

async fn streamed(
    providers: &A2aProviders,
    config: A2AProviderConfig,
    call: &BridgeCall<'_>,
) -> Vec<AgentJson> {
    let events = providers.handle_streaming(config, call).await.unwrap();
    events.map(Result::unwrap).collect().await
}

#[tokio::test]
async fn pydantic_send_forwards_the_agent_headers_and_projects_the_task() {
    let scripted = respond(StatusCode::OK, "application/json", AGENT_TASK);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let (params, litellm_params) = (hello(), BTreeMap::new());
        let headers = BTreeMap::from([("X-Trace".to_owned(), "t-1".to_owned())]);
        let call = BridgeCall {
            request_id: "req-1",
            params: &params,
            litellm_params: &litellm_params,
            api_base: Some(&base),
            agent_extra_headers: Some(&headers),
        };
        providers()
            .handle_non_streaming(A2AProviderConfig::PydanticAI, &call)
            .await
    })
    .await;
    let answer = result.unwrap();
    assert_eq!(answer["id"], "req-1");
    assert_eq!(answer["result"]["parts"][0]["text"], "hello back");
    let headers: Vec<_> = seen
        .iter()
        .map(|request| request.headers["x-trace"].clone())
        .collect();
    assert_eq!(headers, ["t-1"]);
}

#[tokio::test]
async fn pydantic_stream_replays_the_task_as_paced_events() {
    let scripted = respond(StatusCode::OK, "application/json", AGENT_TASK);
    let (events, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let (params, litellm_params) = (hello(), BTreeMap::new());
        let call = BridgeCall {
            request_id: "req-1",
            params: &params,
            litellm_params: &litellm_params,
            api_base: Some(&base),
            agent_extra_headers: None,
        };
        streamed(&providers(), A2AProviderConfig::PydanticAI, &call).await
    })
    .await;
    assert_eq!(
        kinds(&events),
        ["task", "status-update", "artifact-update", "status-update"]
    );
    assert_eq!(
        events[2]["result"]["artifact"]["parts"][0]["text"],
        "hello back"
    );
}

async fn invoke_runtime(base: &str, params: &MessageSendParams, stream: bool) -> Vec<AgentJson> {
    let litellm_params = texts(&[
        ("model", RUNTIME_MODEL),
        ("custom_llm_provider", "bedrock"),
        ("api_key", "agent-jwt"),
        ("aws_bedrock_runtime_endpoint", base),
    ]);
    let call = BridgeCall {
        request_id: "req-1",
        params,
        litellm_params: &litellm_params,
        api_base: None,
        agent_extra_headers: None,
    };
    let config = A2AProviderConfig::BedrockAgentCore;
    if stream {
        streamed(&providers(), config, &call).await
    } else {
        vec![
            providers()
                .handle_non_streaming(config, &call)
                .await
                .unwrap(),
        ]
    }
}

#[rstest]
#[case::send(false, "application/json", RPC_ANSWER, &["message"])]
#[case::stream(true, "text/event-stream", AGENT_EVENTS, &["task", "status-update"])]
#[tokio::test]
async fn agentcore_signs_with_the_agent_key_and_posts_to_the_runtime(
    #[case] stream: bool,
    #[case] content_type: &'static str,
    #[case] body: &'static str,
    #[case] expected: &[&str],
) {
    let scripted = respond(StatusCode::OK, content_type, body);
    let (events, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        invoke_runtime(&base, &hello(), stream).await
    })
    .await;
    assert_eq!(kinds(&events), expected);
    let posted = only(seen);
    assert_eq!(posted.uri, RUNTIME_PATH);
    assert_eq!(posted.headers["authorization"], "Bearer agent-jwt");
    let session = posted.headers["x-amzn-bedrock-agentcore-runtime-session-id"]
        .to_str()
        .unwrap();
    assert!(session.starts_with("litellm-session-"));
    let envelope: AgentJson = serde_json::from_slice(&posted.body).unwrap();
    let expected_params = r#"{
        "configuration":null,"metadata":null,
        "message":{"kind":"message","role":"user","messageId":"m-1","contextId":null,"taskId":null,
            "referenceTaskIds":null,"extensions":null,"metadata":null,
            "parts":[{"kind":"text","text":"hello","metadata":null}]}
    }"#;
    assert_eq!(
        envelope["params"],
        serde_json::from_str::<AgentJson>(expected_params).unwrap()
    );
}

#[rstest]
#[case::no_push(
    r#"{"acceptedOutputModes":["text"]}"#,
    r#"{"acceptedOutputModes":["text"],"blocking":null,"historyLength":null,"pushNotificationConfig":null}"#
)]
#[case::no_auth(
    r#"{"pushNotificationConfig":{"url":"https://example.org/hook","id":"p"}}"#,
    r#"{"acceptedOutputModes":null,"blocking":null,"historyLength":null,
        "pushNotificationConfig":{"url":"https://example.org/hook","id":"p","token":null,"authentication":null}}"#
)]
#[case::with_auth(
    r#"{"blocking":false,"historyLength":0,
        "pushNotificationConfig":{"url":"https://example.org/hook","authentication":{"schemes":["Bearer"]}}}"#,
    r#"{"acceptedOutputModes":null,"blocking":false,"historyLength":0,
        "pushNotificationConfig":{"url":"https://example.org/hook","id":null,"token":null,
            "authentication":{"schemes":["Bearer"],"credentials":null}}}"#
)]
#[case::with_credentials(
    r#"{"pushNotificationConfig":{"url":"https://example.org/hook","token":"notify",
        "authentication":{"schemes":["Bearer"],"credentials":"test-value"}}}"#,
    r#"{"acceptedOutputModes":null,"blocking":null,"historyLength":null,
        "pushNotificationConfig":{"url":"https://example.org/hook","id":null,"token":"notify",
            "authentication":{"schemes":["Bearer"],"credentials":"test-value"}}}"#
)]
#[case::empty_credentials(
    r#"{"pushNotificationConfig":{"url":"https://example.org/hook","token":"",
        "authentication":{"schemes":[],"credentials":""}}}"#,
    r#"{"acceptedOutputModes":null,"blocking":null,"historyLength":null,
        "pushNotificationConfig":{"url":"https://example.org/hook","id":null,"token":"",
            "authentication":{"schemes":[],"credentials":""}}}"#
)]
#[tokio::test]
async fn agentcore_keeps_supplied_fields_and_fills_only_missing_options(
    #[case] configuration: &str,
    #[case] expected_config: &str,
) {
    let message = r#"{"role":"user","kind":"message","messageId":"m-2","taskId":"t-1",
        "contextId":"oracle-session-0123456789abcdef0123456789",
        "referenceTaskIds":[],"extensions":["ext"],"metadata":{"b":2},
        "parts":[{"kind":"file","file":{"bytes":"YQ==","name":"a"}},
                 {"kind":"file","file":{"uri":"https://example.org/doc","mimeType":"text/plain"}},
                 {"kind":"data","data":{"file":{"key":"value"}},"metadata":{"c":3}}]}"#;
    let input =
        format!(r#"{{"configuration":{configuration},"metadata":{{"a":1}},"message":{message}}}"#);
    let params = serde_json::from_str(&input).unwrap();
    let scripted = respond(StatusCode::OK, "application/json", RPC_ANSWER);
    let (events, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        invoke_runtime(&base, &params, false).await
    })
    .await;
    assert_eq!(kinds(&events), ["message"]);
    let posted = only(seen);
    let envelope: AgentJson = serde_json::from_slice(&posted.body).unwrap();
    let expected_message = r#"{"role":"user","kind":"message","messageId":"m-2","taskId":"t-1",
        "contextId":"oracle-session-0123456789abcdef0123456789",
        "referenceTaskIds":[],"extensions":["ext"],"metadata":{"b":2},
        "parts":[{"kind":"file","metadata":null,"file":{"bytes":"YQ==","name":"a","mimeType":null}},
                 {"kind":"file","metadata":null,"file":{"uri":"https://example.org/doc","mimeType":"text/plain","name":null}},
                 {"kind":"data","data":{"file":{"key":"value"}},"metadata":{"c":3}}]}"#;
    let expected = format!(
        r#"{{"configuration":{expected_config},"metadata":{{"a":1}},"message":{expected_message}}}"#
    );
    assert_eq!(
        envelope["params"],
        serde_json::from_str::<AgentJson>(&expected).unwrap()
    );
}

#[rstest]
#[case::push_auth(
    r#"{"message":{"role":"user","messageId":"m-1","parts":[]},
    "configuration":{"pushNotificationConfig":{"url":"https://example.org/hook",
        "authentication":{"schemes":"Bearer"}}}}"#
)]
#[case::unknown_option(
    r#"{"message":{"role":"user","messageId":"m-1","parts":[]},
    "configuration":{"unknown":true}}"#
)]
#[case::missing_file_source(
    r#"{"message":{"role":"user","messageId":"m-1",
    "parts":[{"kind":"file","file":{"name":"a"}}]}}"#
)]
#[tokio::test]
async fn agentcore_rejects_invalid_fields_before_signing(#[case] input: &str) {
    let params = serde_json::from_str(input).unwrap();
    let call = BridgeCall {
        request_id: "req-1",
        params: &params,
        litellm_params: &BTreeMap::new(),
        api_base: None,
        agent_extra_headers: None,
    };
    let answer = providers()
        .handle_non_streaming(A2AProviderConfig::BedrockAgentCore, &call)
        .await;
    assert!(matches!(answer, Err(A2aProviderError::Params(_))));
}

#[tokio::test]
async fn langflow_stream_owns_its_call_and_streams_the_completion() {
    let scripted = respond(StatusCode::OK, "text/event-stream", CHAT_STREAM);
    let (events, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let params = hello();
        let api_base = format!("{base}/v1");
        let litellm_params = texts(&[
            ("model", "gpt-4o-mini"),
            ("custom_llm_provider", "openai"),
            ("api_key", "agent-key"),
            ("api_base", api_base.as_str()),
        ]);
        let call = BridgeCall {
            request_id: "req-1",
            params: &params,
            litellm_params: &litellm_params,
            api_base: None,
            agent_extra_headers: None,
        };
        streamed(&providers(), A2AProviderConfig::LangFlow, &call).await
    })
    .await;
    assert_eq!(
        kinds(&events),
        ["task", "status-update", "artifact-update", "status-update"]
    );
    assert_eq!(
        events[2]["result"]["artifact"]["parts"][0]["text"],
        "Good day"
    );
    let paths: Vec<_> = seen.iter().map(|request| request.uri.as_str()).collect();
    assert_eq!(paths, ["/v1/chat/completions"]);
}

#[rstest]
#[case::agentcore(A2AProviderConfig::BedrockAgentCore)]
#[case::langflow(A2AProviderConfig::LangFlow)]
#[tokio::test]
async fn empty_litellm_params_are_refused_before_any_request(#[case] config: A2AProviderConfig) {
    let (params, litellm_params) = (hello(), BTreeMap::new());
    let call = BridgeCall {
        request_id: "req-1",
        params: &params,
        litellm_params: &litellm_params,
        api_base: None,
        agent_extra_headers: None,
    };
    let error = providers()
        .handle_non_streaming(config, &call)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        A2aProviderError::AgentCore(_) | A2aProviderError::LangFlow(_)
    ));
}

#[tokio::test]
async fn watsonx_calls_share_one_token_from_the_process_cache() {
    let scripted = [
        respond(StatusCode::OK, "application/json", TOKEN_ANSWER),
        respond(StatusCode::OK, "application/json", RUN_TEXT),
        respond(StatusCode::OK, "application/json", RUN_TEXT),
    ];
    let (answers, seen) = exchange(scripted, Duration::ZERO, async |base: String| {
        let params = hello();
        let wxo = texts(&[
            ("cp4d_host", base.as_str()),
            ("instance_id", "inst-1"),
            ("wxo_agent_id", "agent-1"),
            ("api_key", "wxo-key"),
            ("username", "admin"),
        ]);
        let call = BridgeCall {
            request_id: "req-1",
            params: &params,
            litellm_params: &wxo,
            api_base: None,
            agent_extra_headers: None,
        };
        let shared = providers();
        let config = A2AProviderConfig::WatsonxOrchestrate;
        let first = shared.handle_non_streaming(config, &call).await.unwrap();
        let second = shared.handle_non_streaming(config, &call).await.unwrap();
        [first, second]
    })
    .await;
    let replies: Vec<_> = answers
        .iter()
        .map(|answer| answer["result"]["parts"][0]["text"].as_str())
        .collect();
    assert_eq!(replies, [Some("wxo says hi"); 2]);
    let paths: Vec<_> = seen.iter().map(|request| request.uri.as_str()).collect();
    assert_eq!(paths, ["/icp4d-api/v1/authorize", RUNS_PATH, RUNS_PATH]);
    assert!(
        seen[1..]
            .iter()
            .all(|request| request.headers["authorization"] == "Bearer cp4d-token")
    );
}
