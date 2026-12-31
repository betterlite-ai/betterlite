use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;
use tower::ServiceExt as _;

use super::failure_log::recorded_state;
use super::{
    JSON_TYPE, RESPONSE, TEXT_DELTA, answer_for, bare_state, estimate_stream, install,
    parse_events, routed_server, router_config, state_for,
};
use crate::app::inference::failure_logging::tests::CALL_ID;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::router;
use crate::state::ServerState;

struct LateRouter {
    router: Arc<RouterHandle>,
    config: Config,
}

#[async_trait]
impl ModelReadThrough for LateRouter {
    async fn attempt_model(&self, model: &str) -> bool {
        assert_eq!(model, "primary");
        self.router
            .install_from_config(&self.config, false, RouterConstruction::default())
            .unwrap()
    }
}

#[tokio::test]
async fn read_through_installs_the_first_router_for_this_request() {
    let upstream = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test-master}")
    .unwrap();
    let mut server = bare_state(&config);
    assert!(server.shared.router.get().is_none());
    let late = LateRouter {
        router: Arc::clone(&server.shared.router),
        config: router_config(upstream.address, None, "num_retries: 0"),
    };
    Arc::get_mut(&mut server)
        .unwrap()
        .model_read_through
        .read_through = Some(Arc::new(late));
    let response = answer_for(router(server, Router::new(), Router::new()), "primary").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "primary-id");
    assert!(
        upstream
            .finish()
            .unwrap()
            .head
            .contains("Bearer sk-primary")
    );
}

#[rstest]
#[case::window(
    "context_window_fallbacks",
    "This model's maximum context length is 4096 tokens."
)]
#[case::policy(
    "content_policy_fallbacks",
    "invalid_request_error: content_policy_violation"
)]
#[tokio::test]
async fn provider_bad_request_uses_only_the_matching_chain(
    #[case] chain: &str,
    #[case] message: &str,
) {
    let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
    let primary = serve(reply("400 Bad Request", &JSON_TYPE, &body), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let config = router_config(
        primary.address,
        Some(backup.address),
        &format!("num_retries: 0, {chain}: [{{primary: [backup]}}]"),
    );
    let response = answer_for(
        router(state_for(&config), Router::new(), Router::new()),
        "primary",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    primary.finish().unwrap();
    assert!(backup.finish().unwrap().head.contains("Bearer sk-backup"));
}

#[tokio::test]
async fn retry_after_sets_the_deployment_cooldown() {
    let headers = [JSON_TYPE[0], ("retry-after", "75")];
    let upstream = serve(
        reply(
            "429 Too Many Requests",
            &headers,
            r#"{"error":{"message":"slow down"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = router_config(
        upstream.address,
        None,
        "num_retries: 0, allowed_fails: 0, cooldown_time: 5",
    );
    let server = state_for(&config);
    let response = answer_for(
        router(Arc::clone(&server), Router::new(), Router::new()),
        "primary",
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    upstream.finish().unwrap();
    drain_tasks(&server).await;
    let cooldowns = &server.token_limits.as_ref().unwrap().cooldowns;
    let ids = ["primary-id".to_owned()];
    assert_eq!(cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    assert_eq!(
        cooldowns.local_min_cooldown(&ids).unwrap().to_bits(),
        75.0_f64.to_bits()
    );
}

const SSE: (&str, &str) = ("content-type", "text/event-stream");

async fn streamed(server: Arc<ServerState>) -> Response {
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .header("x-litellm-call-id", CALL_ID)
        .body(Body::from(
            r#"{"model":"primary","input":"hello","stream":true}"#,
        ))
        .unwrap();
    let response = router(server, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response
}

async fn content(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn stream_preserves_provider_headers_and_unset_event_fields() {
    let headers = [
        SSE,
        ("x-request-id", "live-call"),
        ("x-request-id", "other"),
        ("x-ratelimit-remaining-requests", "14"),
    ];
    let item = r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"msg_a","type":"message","role":"assistant","status":"completed","content":[]}}"#;
    let events = estimate_stream("response.completed", Some(item), RESPONSE);
    let upstream = serve(reply("200 OK", &headers, &events), Duration::ZERO).unwrap();
    let response = streamed(routed_server(upstream.address, None)).await;
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "live-call, other"
    );
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "14");
    let events_out = parse_events(&content(response).await);
    let Json::Object(done) = &events_out[1] else {
        panic!("expected output item")
    };
    assert_eq!(
        done["type"],
        Json::Text("response.output_item.done".to_owned())
    );
    assert!(!done.contains_key("sequence_number"));
    upstream.finish().unwrap();
}

const LIMIT: &str = r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down","param":null,"sequence_number":2}"#;
const FAILED: &str = r#"{"type":"response.failed","sequence_number":2,"response":{"id":"resp_b","object":"response","status":"failed","error":{"code":"server_error","message":"overloaded"},"model":"gpt-4o","output":[]}}"#;
const CUT: &str = r#"{"type":"response.created","response":{"id":"discarded"}}"#;

#[rstest]
#[case::early_limit("", LIMIT)]
#[case::late_limit(TEXT_DELTA, LIMIT)]
#[case::server("", FAILED)]
#[case::absent("", r#"{"type":"response.failed","response":{"status":"failed"}}"#)]
#[case::null(
    "",
    r#"{"type":"response.failed","response":{"status":"failed","error":null}}"#
)]
#[case::early_end("", CUT)]
#[tokio::test]
async fn stream_recovers_and_logs_the_failed_attempt_once(
    #[case] prefix: &str,
    #[case] failure: &str,
) {
    let before = if prefix.is_empty() {
        String::new()
    } else {
        format!("data: {prefix}\n\n")
    };
    let data = format!("{before}data: {failure}\n\ndata: [DONE]\n\n");
    let primary = serve(reply("200 OK", &[SSE], &data), Duration::ZERO).unwrap();
    let events = estimate_stream("response.completed", None, RESPONSE);
    let backup = serve(reply("200 OK", &[SSE], &events), Duration::ZERO).unwrap();
    let config = router_config(
        primary.address,
        Some(backup.address),
        "num_retries: 0, fallbacks: [{primary: [backup]}]",
    );
    let (server, test, seen) = recorded_state(&config);
    install(&server);
    let response = streamed(Arc::clone(&server)).await;
    if prefix.is_empty() {
        assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
        assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    }
    let body = content(response).await;
    assert!(body.contains("response.completed"), "{body}");
    assert!(!body.contains("rate_limit_exceeded"));
    assert!(!body.contains("response.failed"));
    assert!(!body.contains("discarded"));
    assert_eq!(
        body.contains("response.output_text.delta"),
        !prefix.is_empty()
    );
    primary.finish().unwrap();
    let request = backup.finish().unwrap();
    assert!(request.head.contains("Bearer sk-backup"));
    assert_eq!(
        request.body.contains("interrupted mid-stream"),
        !prefix.is_empty()
    );
    assert_eq!(request.body.contains("output_text"), !prefix.is_empty());
    drain_tasks(&server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert_eq!(test.hooks.calls().failures, 0);
}

const POLICY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","code":"content_policy_violation","message":"unsafe request"}}"#;

#[rstest]
#[case::held_lifecycle(CUT, false)]
#[case::after_output(TEXT_DELTA, true)]
#[tokio::test]
async fn stream_policy_failure_resumes_the_policy_chain(
    #[case] first: &str,
    #[case] continued: bool,
) {
    let data = format!("data: {first}\n\ndata: {POLICY}\n\n");
    let primary = serve(reply("200 OK", &[SSE], &data), Duration::ZERO).unwrap();
    let events = estimate_stream("response.completed", None, RESPONSE);
    let backup = serve(reply("200 OK", &[SSE], &events), Duration::ZERO).unwrap();
    let config = router_config(
        primary.address,
        Some(backup.address),
        "num_retries: 0, content_policy_fallbacks: [{primary: [backup]}]",
    );
    let response = streamed(state_for(&config)).await;
    if !continued {
        assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
        assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    }
    let body = content(response).await;
    assert!(body.contains("response.completed"), "{body}");
    assert!(!body.contains("discarded"));
    assert!(!body.contains("unsafe request"));
    assert_eq!(body.contains("response.output_text.delta"), continued);
    primary.finish().unwrap();
    let request = backup.finish().unwrap();
    assert!(request.head.contains("Bearer sk-backup"));
    assert_eq!(request.body.contains("interrupted mid-stream"), continued);
}

#[rstest]
#[case::ordinary("[DONE]", "fallbacks")]
#[case::policy(POLICY, "content_policy_fallbacks")]
#[tokio::test]
async fn stream_forwards_a_complete_backup_response(#[case] event: &str, #[case] chain: &str) {
    let data = format!("data: {event}\n\n");
    let primary = serve(reply("200 OK", &[SSE], &data), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &JSON_TYPE, RESPONSE), Duration::ZERO).unwrap();
    let config = router_config(
        primary.address,
        Some(backup.address),
        &format!("num_retries: 0, {chain}: [{{primary: [{{model: backup, stream: false}}]}}]"),
    );
    let response = streamed(state_for(&config)).await;
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "1");
    let body = content(response).await;
    let frames = parse_events(&body);
    let [Json::Object(full)] = frames.as_slice() else {
        panic!("{body}")
    };
    assert_eq!(full.get("object"), Some(&Json::Text("response".to_owned())));
    assert!(full.contains_key("output"));
    assert!(!full.contains_key("response"));
    assert!(!full.contains_key("type"));
    assert!(body.contains("hello"));
    assert!(!body.contains("_hidden_params"));
    primary.finish().unwrap();
    let request = backup.finish().unwrap();
    assert!(request.head.contains("Bearer sk-backup"));
    assert!(!request.body.contains(r#""stream":true"#));
}

#[tokio::test]
async fn response_backed_rejection_keeps_the_422_envelope() {
    let upstream = serve(
        reply("422 Unprocessable Entity", &JSON_TYPE, "unprocessable"),
        Duration::ZERO,
    )
    .unwrap();
    let config = router_config(upstream.address, None, "num_retries: 0");
    let response = answer_for(
        router(state_for(&config), Router::new(), Router::new()),
        "primary",
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let actual = serde_json::from_str::<Json>(&content(response).await).unwrap();
    let expected=serde_json::from_str::<Json>(r#"{"error":{"message":"OpenAIException - unprocessable","type":"invalid_request_error","param":null,"code":"422"}}"#).unwrap();
    assert_eq!(actual, expected);
    upstream.finish().unwrap();
}

#[tokio::test]
async fn policy_recovery_resumes_from_the_current_group() {
    let rejected = format!("data: {POLICY}\n\n");
    let primary = serve(reply("200 OK", &[SSE], &rejected), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &[SSE], &rejected), Duration::ZERO).unwrap();
    let events = estimate_stream("response.completed", None, RESPONSE);
    let final_host = serve(reply("200 OK", &[SSE], &events), Duration::ZERO).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String,String>::new(),
    }.load(&format!(
        "general_settings: {{master_key: sk-test-master}}
model_list:
  - model_name: primary
    model_info: {{id: primary-id}}
    litellm_params: {{model: openai/gpt-4o, api_base: http://{}/v1, api_key: sk-primary}}
  - model_name: backup
    model_info: {{id: backup-id}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: http://{}/v1, api_key: sk-backup}}
  - model_name: last
    model_info: {{id: last-id}}
    litellm_params: {{model: openai/gpt-4o, api_base: http://{}/v1, api_key: sk-last}}
router_settings: {{num_retries: 0, max_fallbacks: 2, content_policy_fallbacks: [{{primary: [backup]}}, {{backup: [primary, last]}}]}}",
        primary.address, backup.address, final_host.address
    )).unwrap();
    let response = streamed(state_for(&config)).await;
    assert_eq!(response.headers()["x-litellm-model-id"], "last-id");
    assert_eq!(response.headers()["x-litellm-attempted-fallbacks"], "2");
    let body = content(response).await;
    assert!(body.contains("response.completed"), "{body}");
    primary.finish().unwrap();
    backup.finish().unwrap();
    assert!(final_host.finish().unwrap().head.contains("Bearer sk-last"));
}

#[tokio::test]
async fn exhausted_policy_chain_releases_held_events_and_logs_once() {
    let data = format!("data: {CUT}\n\ndata: {POLICY}\n\n");
    let primary = serve(reply("200 OK", &[SSE], &data), Duration::ZERO).unwrap();
    let config = router_config(primary.address, None, "num_retries: 0");
    let (server, _, seen) = recorded_state(&config);
    install(&server);
    let response = streamed(Arc::clone(&server)).await;
    let body = content(response).await;
    assert!(body.contains("response.created"), "{body}");
    assert!(body.contains("unsafe request"), "{body}");
    primary.finish().unwrap();
    drain_tasks(&server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

#[tokio::test]
async fn stream_retry_exposes_the_router_counts() {
    let events = estimate_stream("response.completed", None, RESPONSE);
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &JSON_TYPE, super::FAILURE),
        reply("200 OK", &[SSE], &events),
    ])
    .unwrap();
    let response = streamed(routed_server(upstream.address, None)).await;
    assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
    assert_eq!(response.headers()["x-litellm-max-retries"], "1");
    assert!(content(response).await.contains("response.completed"));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[rstest]
#[case::rate_limit(LIMIT, "rate_limit_exceeded")]
#[case::invalid_prompt(
    r#"{"type":"error","code":"invalid_prompt","message":"bad input"}"#,
    "invalid_prompt"
)]
#[tokio::test]
async fn failed_first_frame_keeps_provider_metadata_and_code(
    #[case] event: &str,
    #[case] code: &str,
) {
    let data = format!("data: {event}\n\n");
    let headers = [
        SSE,
        ("x-request-id", "failed-call"),
        ("x-ratelimit-remaining-requests", "0"),
    ];
    let primary = serve(reply("200 OK", &headers, &data), Duration::ZERO).unwrap();
    let backup = serve(
        reply(
            "200 OK",
            &[SSE],
            &estimate_stream("response.completed", None, RESPONSE),
        ),
        Duration::ZERO,
    )
    .unwrap();
    let settings = if code == "invalid_prompt" {
        "num_retries: 0, fallbacks: [{primary: [backup]}]"
    } else {
        "num_retries: 0"
    };
    let config = router_config(primary.address, Some(backup.address), settings);
    let (server, _, seen) = recorded_state(&config);
    install(&server);
    let response = streamed(Arc::clone(&server)).await;
    assert_eq!(response.headers()["x-litellm-model-id"], "primary-id");
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "failed-call"
    );
    assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "0");
    assert_failure_code(&content(response).await, code);
    drain_tasks(&server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    primary.finish().unwrap();
    assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn empty_backup_replays_the_primary_lifecycle_before_failure() {
    let data = format!("data: {CUT}\n\ndata: [DONE]\n\n");
    let primary = serve(reply("200 OK", &[SSE], &data), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &[SSE], "data: [DONE]\n\n"), Duration::ZERO).unwrap();
    let response = streamed(routed_server(primary.address, Some(backup.address))).await;
    let body = content(response).await;
    let frames = parse_events(&body);
    let [Json::Object(created), Json::Object(failed)] = frames.as_slice() else {
        panic!("{body}")
    };
    assert_eq!(created["type"], Json::Text("response.created".to_owned()));
    assert!(body.contains("discarded"));
    assert_eq!(failed["type"], Json::Text("response.failed".to_owned()));
    assert!(!body.contains("response.completed"));
    primary.finish().unwrap();
    backup.finish().unwrap();
}

#[tokio::test]
async fn failed_response_usage_is_added_to_the_backup_terminal_event() {
    let failed = FAILED.replace(
        r#""output":[]"#,
        r#""output":[],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}"#,
    );
    let primary = serve(
        reply("200 OK", &[SSE], &format!("data: {failed}\n\n")),
        Duration::ZERO,
    )
    .unwrap();
    let events = estimate_stream("response.completed", None, RESPONSE);
    let backup = serve(reply("200 OK", &[SSE], &events), Duration::ZERO).unwrap();
    let response = streamed(routed_server(primary.address, Some(backup.address))).await;
    let frames = parse_events(&content(response).await);
    let usage = super::terminal_usage(&frames);
    assert_eq!(usage["input_tokens"], Json::Number(Number::from(3_i64)));
    assert_eq!(usage["output_tokens"], Json::Number(Number::from(5_i64)));
    assert_eq!(usage["total_tokens"], Json::Number(Number::from(8_i64)));
    primary.finish().unwrap();
    backup.finish().unwrap();
}

fn assert_failure_code(body: &str, code: &str) {
    let frames = parse_events(body);
    let [Json::Object(frame)] = frames.as_slice() else {
        panic!("{body}")
    };
    assert_eq!(frame["type"], Json::Text("response.failed".to_owned()));
    let Json::Object(failure) = &frame["response"] else {
        panic!("{body}")
    };
    let Json::Object(error) = &failure["error"] else {
        panic!("{body}")
    };
    assert_eq!(error["code"], Json::Text(code.to_owned()));
}
