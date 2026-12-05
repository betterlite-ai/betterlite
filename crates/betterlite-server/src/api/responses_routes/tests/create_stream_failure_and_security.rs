use super::RESPONSE;
use crate::api::responses_routes::handler::create;
use crate::auth::auth_key_lookup::tests::{caller_through_key_stage, master_caller};
use crate::cache_settings_read::route::stored_cipher;
use crate::pre_call_step::PreCallOutput;
use crate::routes::{router, tests::state_for};
use axum::routing::post;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::Response,
};
use betterlite_config::{loader::ConfigLoader, types::Config};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_id_security::owned_id::{
    DecodedResponseId, decode_owned_response_id,
};
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use std::{
    collections::BTreeMap,
    str::FromStr as _,
    str::from_utf8,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tower::ServiceExt as _;

#[derive(Clone, Copy, Debug)]
pub(super) enum Terminal {
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Pace {
    Immediate,
    Delayed,
}

#[rstest]
#[case::failed(Terminal::Failed, Pace::Immediate)]
#[case::terminal_suppresses_failure(Terminal::Completed, Pace::Immediate)]
#[case::keepalive_before_provider(Terminal::Failed, Pace::Delayed)]
#[tokio::test]
async fn create_stream_failure_and_security(#[case] terminal: Terminal, #[case] pace: Pace) {
    stream_exchange(terminal, pace).await;
}

pub(super) async fn stream_exchange(terminal: Terminal, pace: Pace) {
    let (app, upstream) = stream_fixture(terminal, pace);
    let text = stream_text(app).await;
    if matches!(pace, Pace::Delayed) {
        assert!(text.starts_with(": ping\n\n"));
    }
    assert_stream_events(&text, matches!(terminal, Terminal::Completed));
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}

#[tokio::test]
async fn aliased_stream_keeps_the_client_model_on_every_event() {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{RESPONSE}}}"#);
    let stream = format!("data: {created}\n\ndata: [DONE]\n\n");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  model_alias_map:\n    client-model: gpt-4o\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let response = post_stream(app, "client-model").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let events = parse_events(from_utf8(&bytes).unwrap());
    let Some(Json::Object(first)) = events.first() else {
        panic!("expected a created event")
    };
    assert_eq!(
        first.get("model"),
        Some(&Json::Text(String::from("client-model")))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn streamed_events_keep_the_provider_omission() {
    let response = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_a","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{response}}}"#);
    let completed =
        format!(r#"{{"type":"response.completed","sequence_number":1,"response":{response}}}"#);
    let stream = format!("data: {created}\n\ndata: {completed}\n\ndata: [DONE]\n\n");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let events = parse_events(&stream_text(app).await);
    assert_eq!(events.len(), 2);
    assert_omitted_fields(&events[0]);
    assert_omitted_fields(&events[1]);
    upstream.finish().unwrap();
}

#[tokio::test]
async fn known_error_events_keep_the_coalesced_code() {
    let stream = "data: {\"type\":\"error\",\"sequence_number\":0,\"error\":{\"type\":\"invalid_request_error\",\"message\":\"boom\"}}\n\ndata: [DONE]\n\n";
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], stream),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let events = parse_events(&stream_text(app).await);
    let Some(Json::Object(event)) = events.first() else {
        panic!("expected an error event")
    };
    let Some(Json::Object(error)) = event.get("error") else {
        panic!("expected an error object")
    };
    assert_eq!(
        error.get("code"),
        Some(&Json::Text(String::from("unknown_error")))
    );
    upstream.finish().unwrap();
}

// A provider that omits phase and logprobs must not see betterlite's typed records add them back.
fn assert_omitted_fields(event: &Json) {
    let Json::Object(fields) = event else {
        panic!("expected event")
    };
    let Some(Json::Object(response)) = fields.get("response") else {
        panic!("expected response")
    };
    let Some(Json::List(output)) = response.get("output") else {
        panic!("expected output")
    };
    let Some(Json::Object(item)) = output.first() else {
        panic!("expected item")
    };
    assert!(!item.contains_key("phase"));
    let Some(Json::List(content)) = item.get("content") else {
        panic!("expected content")
    };
    let Some(Json::Object(part)) = content.first() else {
        panic!("expected part")
    };
    assert!(!part.contains_key("logprobs"));
}

#[rstest]
#[case::ordinary("", false, 403)]
#[case::disabled("  disable_responses_id_security: true\n", false, 200)]
#[case::allowed("  allow_unmanaged_response_ids: true\n", false, 200)]
#[case::admin("", true, 200)]
#[tokio::test]
async fn unmanaged_id_policy_precedes_http(
    #[case] settings: &str,
    #[case] admin: bool,
    #[case] status: u16,
) {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n  dangerously_allow_mock_testing_request_params: true\n{settings}"
    )).unwrap();
    let state = super::blocked_create_body_and_stream::services(&config);
    let caller = if admin {
        master_caller()
    } else {
        caller_through_key_stage(r#"{"user_id":"owner-a","team_id":"team-a"}"#)
    };
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(state));
    let mut request = Request::post("/v1/responses").header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-4o","input":"hello","previous_response_id":"resp_unissued","mock_response":"hello"}"#)).unwrap();
    request.extensions_mut().insert(caller);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    if status == 403 {
        assert!(text.contains("permission_error"));
        assert!(text.contains(r#""param":null"#));
        assert!(text.contains(r#""code":"403""#));
    } else {
        assert!(text.contains("output_text"));
    }
}

#[tokio::test]
async fn managed_id_decodes_to_the_admitted_owner() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\n", upstream.address
    )).unwrap();
    let state = super::blocked_create_body_and_stream::services(&config);
    let caller = caller_through_key_stage(r#"{"user_id":"owner-a","team_id":"team-a"}"#);
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(state));
    let mut request = Request::post("/v1/responses")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"gpt-4o","input":"hello"}"#))
        .unwrap();
    request.extensions_mut().insert(caller);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_managed_id(&bytes, &config);
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}

#[tokio::test]
async fn synthetic_events_preserve_output_and_usage() {
    use crate::api::responses_routes::stream::synthetic;
    use betterlite_core::api::responses_create_http::service::{CreateSynthetic, StreamSetup};
    let live = synthetic(CreateSynthetic {
        setup: StreamSetup {
            model: String::from("gpt-4o"),
            custom_llm_provider: String::from("openai"),
            litellm_metadata: None,
            request_data: None,
            call_type: Some(String::from("responses")),
        },
        response: serde_json::from_str(RESPONSE).unwrap(),
    })
    .await
    .unwrap();
    assert_eq!(live.setup.model, "gpt-4o");
    let events = collect_payloads(live).await;
    assert_synthetic_terminal(&events);
}

#[test]
fn response_headers_preserve_admission_and_logging() {
    use crate::api::responses_routes::processing::headers;
    use crate::custom_headers::custom_headers;
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_config::sections::detailed_timing::DetailedTiming;
    let prepared = header_output();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"tpm_limit":100,"allowed_model_region":"eu"}"#).unwrap(),
    ))
    .unwrap();
    let input = headers("version-a", &prepared, Some(&key)).unwrap();
    let wire = custom_headers(&input, DetailedTiming::default());
    assert_eq!(wire["x-litellm-call-id"], "call-headers");
    assert_eq!(wire["x-litellm-version"], "version-a");
    assert_eq!(wire["x-litellm-key-tpm-limit"], "100");
    assert_eq!(wire["x-litellm-model-region"], "eu");
    assert_eq!(wire["x-litellm-key-remaining-requests-group-a"], "7");
    assert_eq!(wire["x-litellm-model-name"], "deployment-a");
    assert_eq!(wire["x-litellm-overhead-duration-ms"], "12.5");
}

fn stream_fixture(terminal: Terminal, pace: Pace) -> (Router, Serving) {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{RESPONSE}}}"#);
    let last = match terminal {
        Terminal::Completed => {
            format!(r#"{{"type":"response.completed","sequence_number":1,"response":{RESPONSE}}}"#)
        }
        Terminal::Failed => String::from("not-json"),
    };
    let stream = format!("data: {created}\n\ndata: {last}\n\n");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &stream),
        match pace {
            Pace::Delayed => Duration::from_millis(100),
            Pace::Immediate => Duration::ZERO,
        },
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 0.01\n", upstream.address
    )).unwrap();
    let app = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    (app, upstream)
}

async fn post_stream(app: Router, model: &str) -> Response {
    app.oneshot(
        Request::post("/v1/responses")
            .header("authorization", "Bearer sk-test-master")
            .header("content-type", "application/json")
            .body(Body::from(format!(
                r#"{{"model":"{model}","input":"hello","stream":true}}"#
            )))
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn stream_text(app: Router) -> String {
    let response = post_stream(app, "gpt-4o").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn assert_stream_events(text: &str, terminal: bool) {
    let events = parse_events(text);
    assert_eq!(events.len(), 2);
    let Json::Object(first) = &events[0] else {
        panic!("expected event")
    };
    let Json::Object(last_event) = &events[1] else {
        panic!("expected event")
    };
    assert_eq!(
        last_event.get("type"),
        Some(&Json::Text(String::from(if terminal {
            "response.completed"
        } else {
            "response.failed"
        })))
    );
    let Some(Json::Object(first_response)) = first.get("response") else {
        panic!("expected response")
    };
    let Some(Json::Object(last_response)) = last_event.get("response") else {
        panic!("expected response")
    };
    assert_eq!(first_response.get("id"), last_response.get("id"));
    assert_created_event(first);
    if terminal {
        assert_output_usage(last_response);
    }
    assert_eq!(
        last_event.get("sequence_number"),
        Some(&Json::Number(serde_json::Number::from(1_i64)))
    );
}

fn assert_created_event(first: &IndexMap<String, Json>) {
    assert_eq!(
        first.get("type"),
        Some(&Json::Text(String::from("response.created")))
    );
    assert_eq!(
        first.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    let Some(Json::Object(response)) = first.get("response") else {
        panic!("expected response")
    };
    // the created event carries no cost; only the billed terminal is stamped
    let Some(Json::Object(usage)) = response.get("usage") else {
        panic!("expected usage")
    };
    assert_eq!(usage.get("cost"), None);
}

pub(super) fn parse_events(text: &str) -> Vec<Json> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|payload| *payload != "[DONE]")
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect()
}

fn assert_output_usage(last_response: &IndexMap<String, Json>) {
    let Json::Object(original) = serde_json::from_str::<Json>(RESPONSE).unwrap() else {
        panic!("expected fixture")
    };
    assert_eq!(last_response.get("output"), original.get("output"));
    let Some(Json::Object(usage)) = last_response.get("usage") else {
        panic!("expected usage")
    };
    assert_eq!(
        usage.get("input_tokens"),
        Some(&Json::Number(serde_json::Number::from(2_i32)))
    );
    assert_eq!(
        usage.get("output_tokens"),
        Some(&Json::Number(serde_json::Number::from(3_i32)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(serde_json::Number::from(5_i32)))
    );
    assert_eq!(
        usage.get("cost"),
        Some(&Json::Number(
            serde_json::Number::from_str("0.000035").unwrap()
        ))
    );
}

fn assert_managed_id(bytes: &[u8], config: &Config) {
    let cipher = stored_cipher(config.general_settings.cipher.clone());
    let Json::Object(body) = serde_json::from_slice::<Json>(bytes).unwrap() else {
        panic!("expected response");
    };
    let Some(Json::Text(id)) = body.get("id") else {
        panic!("expected response id");
    };
    let decoded =
        decode_owned_response_id(id.as_bytes(), cipher.as_ref(), ApiLimits::default()).unwrap();
    let DecodedResponseId::Managed {
        original_id,
        user_id,
        team_id,
    } = decoded
    else {
        panic!("expected managed id");
    };
    assert_eq!(user_id, "owner-a");
    assert_eq!(team_id, "team-a");
    assert_eq!(
        decode_response_id(&original_id).response_id.as_deref(),
        Some("resp_a")
    );
}

async fn collect_payloads(mut live: CreateLive) -> Vec<Json> {
    let mut events = Vec::new();
    while let Some(payload) = live.source.next_payload().await {
        events.push(serde_json::from_slice::<Json>(&payload.unwrap()).unwrap());
    }
    events
}

fn assert_synthetic_terminal(events: &[Json]) {
    let Some(Json::Object(last)) = events.last() else {
        panic!("missing terminal event")
    };
    assert_eq!(
        last.get("type"),
        Some(&Json::Text(String::from("response.completed")))
    );
    let Some(Json::Object(response)) = last.get("response") else {
        panic!("missing response")
    };
    let Json::Object(original) = serde_json::from_str::<Json>(RESPONSE).unwrap() else {
        panic!("invalid fixture")
    };
    assert_eq!(response.get("output"), original.get("output"));
    let Some(Json::Object(usage)) = response.get("usage") else {
        panic!("missing usage")
    };
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(serde_json::Number::from(5_i32)))
    );
}

fn header_output() -> PreCallOutput {
    use betterlite_logging::logging_state::correlation::{
        CorrelationContext, CorrelationSettings, CorrelationSetup,
    };
    use betterlite_logging::logging_state::{LoggingInit, LoggingState};
    use betterlite_redact::secret::Redactor;

    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"gpt-4o","call_type":"aresponses","start_time":"2026-01-01T00:00:00Z","litellm_call_id":"call-headers","function_id":"function-a","litellm_params":{"metadata":{"deployment":"deployment-a"}}}"#,
    )
    .unwrap();
    let mut context = CorrelationContext::default();
    let mut logging = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(8).unwrap(),
        || String::from("trace-a"),
        || Duration::ZERO,
    )
    .unwrap();
    logging
        .response_timing_metrics
        .insert(String::from("litellm_overhead_time_ms"), 12.5_f64);
    PreCallOutput {
        data: serde_json::from_str(
            r#"{"metadata":{"model_group":"group-a","litellm-key-remaining-requests-group-a":7}}"#,
        )
        .unwrap(),
        logging,
    }
}
