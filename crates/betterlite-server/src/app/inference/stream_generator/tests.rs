#![cfg(test)]

mod live;
mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::StreamItem as GuardItem;
use betterlite_error::facts::ErrorCode;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use bytes::Bytes;
use rstest::rstest;

use super::hooks::hook_failure;
use super::stream_generator;
use super::wrap::Crossing;
use crate::guardrails::callback_caps::errors::{ProxyHookError, is_client_error};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::keepalive_interval::PingSetting;
use crate::proxy_logging::state::callbacks;
use crate::sse_data_generator::types::{
    FailureKind, FailureParam, FailureType, SseDataGenerator, StreamFailure,
};
use crate::state::ServerState;
use crate::stream_chunks::{ChunkKind, StreamItem};
use live::live_hooks;
use support::{
    ROUTER_CONFIG, RecordedCleanup, RecordingHooks, armed_parking, chunk, drained, frame_body,
    frames, list_callback, request, server_state,
};

const CHAT_CHUNK: &str = r#"{"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hi"}}]}"#;

const RAW_FRAME: &[u8] = b"data: {\"raw\":1}\n\n";

const HIDDEN: &str = r#"{"model_id":"d1"}"#;

const CHUNK_HOOK: StreamingHooks = StreamingHooks {
    chunk: true,
    iterator: false,
};

const ITERATOR_WRAP: StreamingHooks = StreamingHooks {
    chunk: false,
    iterator: true,
};

fn streaming(hooks: StreamingHooks) -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
        filter_listed_models: false,
        request: RequestHooks::default(),
        post_call: PostCallHooks::default(),
        headers: HeaderHooks::default(),
        streaming: hooks,
    }
}

async fn built(state: &ServerState) -> SseDataGenerator<UserAPIKeyAuth> {
    stream_generator(state, Arc::new(RecordedCleanup::default()), None).await
}

fn failure(message: &str, status_code: Option<u16>) -> StreamFailure {
    StreamFailure {
        message: message.to_owned(),
        error_type: FailureType::Text("rate_limit_error".to_owned()),
        param: FailureParam::Text("model".to_owned()),
        status_code,
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

#[tokio::test]
async fn stream_generator_without_callbacks_neither_wraps_nor_hooks_chunks() {
    let state = server_state("model_list: []\n");
    let generator = built(&state).await;
    assert!(!generator.hooks.needs_iterator_wrap());
    assert!(!generator.hooks.needs_per_chunk_hook());
}

#[rstest]
#[case::chunk_override(streaming(CHUNK_HOOK), false, true)]
#[case::iterator_override(streaming(ITERATOR_WRAP), true, false)]
#[tokio::test]
async fn stream_generator_flags_follow_the_listed_callbacks(
    #[case] overrides: HookOverrides,
    #[case] wraps: bool,
    #[case] per_chunk: bool,
) {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, overrides);
    let generator = built(&state).await;
    assert_eq!(generator.hooks.needs_iterator_wrap(), wraps);
    assert_eq!(generator.hooks.needs_per_chunk_hook(), per_chunk);
}

#[tokio::test]
async fn stream_generator_per_chunk_hook_edits_the_chunk() {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, streaming(CHUNK_HOOK));
    let hooks = Arc::new(RecordingHooks::default());
    callbacks::install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingHooks>::clone(&hooks),
    );
    let generator = built(&state).await;
    let items = vec![
        Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, "{}")),
        Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, "{}")),
    ];
    let written = frames(&generator, items, request(r#"{"model":"gpt-4o"}"#), false).await;
    assert_eq!(
        frame_body(&written[0]).get("edited"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        frame_body(&written[1]).get("edited"),
        Some(&Json::Bool(true))
    );
    let seen = hooks.chunks.lock().unwrap().clone();
    let model = Some(serde_json::from_str(r#""gpt-4o""#).unwrap());
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].str_so_far, None);
    assert_eq!(seen[1].str_so_far.as_deref(), Some("hi"));
    assert!(seen[0].per_chunk);
    assert_eq!(seen[0].model, model);
}

#[tokio::test]
async fn stream_generator_live_hooks_run_the_listed_callback_chunk_hook() {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, streaming(CHUNK_HOOK));
    callbacks::install_hooks_service(&state.shared.proxy_logging, Arc::new(live_hooks()));
    let generator = built(&state).await;
    let items = vec![Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, "{}"))];
    let written = frames(&generator, items, request("{}"), false).await;
    assert_eq!(
        frame_body(&written[0]).get("streamed"),
        Some(&Json::Text("hi".to_owned()))
    );
}

#[tokio::test]
async fn stream_generator_chunk_passes_unchanged_without_a_hooks_service() {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, streaming(CHUNK_HOOK));
    let generator = built(&state).await;
    let items = vec![Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, "{}"))];
    let written = frames(&generator, items, request("{}"), false).await;
    assert_eq!(frame_body(&written[0]).get("edited"), None);
    assert_eq!(
        frame_body(&written[0]).get("id"),
        Some(&Json::Text("c1".to_owned()))
    );
}

#[tokio::test]
async fn stream_generator_iterator_wrap_sees_chunk_bytes_and_text_in_their_places() {
    let state = server_state("model_list: []\n");
    let seen = list_callback(&state, streaming(ITERATOR_WRAP));
    let generator = built(&state).await;
    let items = vec![
        Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, HIDDEN)),
        Ok(StreamItem::Bytes(Bytes::from_static(RAW_FRAME))),
        Ok(StreamItem::Text("plain".to_owned())),
    ];
    let written = frames(&generator, items, request("{}"), false).await;
    let entered = seen.lock().unwrap().clone();
    let GuardItem::Json(GuardrailValue::Object(fields)) = &entered[0] else {
        panic!("the chunk reached the guardrails as {:?}", entered[0]);
    };
    let hidden = fields.get("_hidden_params").unwrap();
    assert_eq!(serde_json::to_string(hidden).unwrap(), HIDDEN);
    assert_eq!(
        fields.get("id"),
        Some(&GuardrailValue::Text("c1".to_owned()))
    );
    assert_eq!(
        entered[1..],
        [
            GuardItem::Bytes(RAW_FRAME.to_vec()),
            GuardItem::Json(GuardrailValue::Text("plain".to_owned())),
        ]
    );
    let first = frame_body(&written[0]);
    assert_eq!(first.get("_hidden_params"), None);
    assert_eq!(first.get("id"), Some(&Json::Text("c1".to_owned())));
    assert_eq!(
        written[1..],
        [
            "data: {\"raw\":1}\n\n",
            "data: plain\n\n",
            "data: [DONE]\n\n"
        ]
    );
}

#[tokio::test]
async fn stream_generator_without_a_wrapping_callback_skips_the_guardrails() {
    let state = server_state("model_list: []\n");
    let seen = list_callback(&state, streaming(CHUNK_HOOK));
    let generator = built(&state).await;
    let items = vec![Ok(StreamItem::Text("plain".to_owned()))];
    let written = frames(&generator, items, request("{}"), false).await;
    assert_eq!(written, ["data: plain\n\n", "data: [DONE]\n\n"]);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stream_generator_failure_reaches_the_hook_on_a_copy_of_the_request() {
    let state = server_state("model_list: []\n");
    let hooks = Arc::new(RecordingHooks::default());
    callbacks::install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingHooks>::clone(&hooks),
    );
    let cleanup = Arc::new(RecordedCleanup::default());
    let generator = stream_generator(&state, Arc::<RecordedCleanup>::clone(&cleanup), None).await;
    let items = vec![Err(failure("rate limited", Some(429)))];
    let data = request(r#"{"litellm_logging_obj":"handle","model":"gpt-4o"}"#);
    let written = frames(&generator, items, data, false).await;
    let failures = hooks.failures.lock().unwrap().clone();
    assert_eq!(failures.len(), 1);
    // a provider 429 is no HTTPException or ProxyException, so the llm_exceptions alert still goes out
    assert_eq!(
        failures[0].error,
        ProxyHookError::Other("rate limited".to_owned())
    );
    assert!(!is_client_error(&failures[0].error));
    assert!(!failures[0].data.contains_key("litellm_logging_obj"));
    let kept = cleanup.request_data.lock().unwrap().clone();
    assert!(kept[0].contains_key("litellm_logging_obj"));
    let error = frame_body(&written[0]);
    let Some(Json::Object(fields)) = error.get("error") else {
        panic!("the failure frame is {}", written[0]);
    };
    assert_eq!(
        fields.get("message"),
        Some(&Json::Text("rate limited".to_owned()))
    );
    assert_eq!(fields.get("code"), Some(&Json::Text("429".to_owned())));
}

#[tokio::test]
async fn stream_generator_an_http_failure_reaches_the_hook_as_an_http_exception() {
    let state = server_state("model_list: []\n");
    let hooks = Arc::new(RecordingHooks::default());
    callbacks::install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingHooks>::clone(&hooks),
    );
    let generator = built(&state).await;
    let mut bare = failure("broken", None);
    bare.kind = FailureKind::Http;
    // the Responses error state answers with a frame, where the plain generator raises the HTTPException again
    let _written = frames(&generator, vec![Err(bare)], request("{}"), true).await;
    let error = hooks.failures.lock().unwrap()[0].error.clone();
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 500,
            detail: "broken".to_owned()
        }
    );
}

#[tokio::test]
async fn stream_generator_a_chunk_hook_error_reaches_the_failure_hook_as_raised() {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, streaming(CHUNK_HOOK));
    let raised = ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: true,
    };
    let hooks = Arc::new(RecordingHooks {
        chunks: Mutex::default(),
        failures: Mutex::default(),
        chunk_error: Some(raised.clone()),
    });
    callbacks::install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingHooks>::clone(&hooks),
    );
    let generator = built(&state).await;
    let items = vec![Ok(chunk(ChunkKind::ModelStream, CHAT_CHUNK, "{}"))];
    let _written = frames(&generator, items, request("{}"), false).await;
    let error = hooks.failures.lock().unwrap()[0].error.clone();
    assert_eq!(error, raised);
    assert!(!is_client_error(&error));
}

#[rstest]
#[case::status("not_found", None, Some(404), "not_found_error")]
#[case::custom_code("bad", Some(ErrorCode::Text("custom_code".to_owned())), Some(400), "custom_code")]
#[case::quota_type("insufficient_quota", None, Some(400), "insufficient_quota")]
#[tokio::test]
async fn stream_generator_responses_error_state_formats_the_failure(
    #[case] error_type: &str,
    #[case] code: Option<ErrorCode>,
    #[case] status: Option<u16>,
    #[case] expected: &str,
) {
    let state = server_state("model_list: []\n");
    let generator = built(&state).await;
    let mut failed = failure("rate limited", status);
    failed.error_type = FailureType::Text(error_type.to_owned());
    failed.code = code.map(Box::new);
    let written = frames(&generator, vec![Err(failed)], request("{}"), true).await;
    assert!(written[0].contains("response.failed"), "{}", written[0]);
    assert!(written[0].contains("rate limited"), "{}", written[0]);
    assert!(
        written[0].contains(&format!(r#""code":"{expected}""#)),
        "{}",
        written[0]
    );
    assert_eq!(written.last().map(String::as_str), Some("data: [DONE]\n\n"));
}

#[tokio::test]
async fn stream_generator_responses_error_state_keeps_the_streamed_response_id() {
    let state = server_state("model_list: []\n");
    let generator = built(&state).await;
    let created = r#"{"type":"response.created","response":{"id":"resp_1","model":"m"}}"#;
    let items = vec![
        Ok(chunk(ChunkKind::Plain, created, "{}")),
        Err(failure("down", None)),
    ];
    let written = frames(&generator, items, request("{}"), true).await;
    assert!(written[0].contains("response.created"), "{}", written[0]);
    assert!(written[1].contains(r#""id":"resp_1""#), "{}", written[1]);
}

#[tokio::test]
async fn stream_generator_has_no_keepalive_router_without_one_installed() {
    let state = server_state(ROUTER_CONFIG);
    assert!(built(&state).await.router.is_none());
}

#[tokio::test]
async fn stream_generator_passes_the_router_view_as_the_keepalive_router() {
    let state = server_state(ROUTER_CONFIG);
    let config = state.config.clone();
    assert!(
        state
            .shared
            .router
            .install_from_config(
                &config,
                false,
                &state.shared.secrets,
                &state.shared.environment
            )
            .unwrap()
    );
    let generator = built(&state).await;
    let router = generator.router.unwrap();
    assert_eq!(router.group_deployments(Some("gpt-4o")).len(), 1);
    assert!(router.group_deployments(Some("claude")).is_empty());
}

#[rstest]
#[case::model_router("model-router", true)]
#[case::plain_model("gpt-4o", false)]
#[tokio::test]
async fn stream_generator_azure_router_check_reads_the_model(
    #[case] model: &str,
    #[case] routed: bool,
) {
    let state = server_state("model_list: []\n");
    assert_eq!((built(&state).await.is_model_router)(model), routed);
}

#[tokio::test]
async fn stream_generator_reads_the_keepalive_and_fallback_error_settings() {
    let yaml = "model_list: []\nlitellm_settings:\n  sse_keepalive_ping_interval_seconds: 5\ngeneral_settings:\n  expose_fallback_errors_to_caller: true\n";
    let generator = built(&server_state(yaml)).await;
    assert_eq!(generator.global_keepalive, Some(PingSetting::Seconds(5.0)));
    assert!(generator.expose_fallback_errors);
}

#[tokio::test]
async fn stream_generator_settings_default_to_no_keepalive_and_hidden_errors() {
    let generator = built(&server_state("model_list: []\n")).await;
    assert_eq!(generator.global_keepalive, None);
    assert!(!generator.expose_fallback_errors);
}

#[tokio::test]
async fn stream_generator_fires_the_deferred_logging_after_an_unwrapped_stream() {
    let state = server_state("model_list: []\n");
    let runs = Arc::new(AtomicUsize::new(0));
    let parking = armed_parking(&runs);
    let cleanup = Arc::new(RecordedCleanup::default());
    let generator = stream_generator(&state, cleanup, Some(Arc::clone(&parking))).await;
    let items = vec![Ok(StreamItem::Text("plain".to_owned()))];
    let _written = frames(&generator, items, request("{}"), false).await;
    drained(&parking).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stream_generator_wrapped_stream_fires_the_deferred_logging_once() {
    let state = server_state("model_list: []\n");
    let _seen = list_callback(&state, streaming(ITERATOR_WRAP));
    let runs = Arc::new(AtomicUsize::new(0));
    let parking = armed_parking(&runs);
    let cleanup = Arc::new(RecordedCleanup::default());
    let generator = stream_generator(&state, cleanup, Some(Arc::clone(&parking))).await;
    let items = vec![Ok(StreamItem::Text("plain".to_owned()))];
    let _written = frames(&generator, items, request("{}"), false).await;
    drained(&parking).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

fn crossing() -> Crossing {
    Crossing {
        latest: Arc::new(Mutex::new(ChunkKind::Plain)),
        upstream: Arc::new(Mutex::new(None)),
    }
}

#[rstest]
#[case::model_stream(chunk(ChunkKind::ModelStream, CHAT_CHUNK, HIDDEN))]
#[case::event(chunk(ChunkKind::Event, r#"{"type":"response.created"}"#, "{}"))]
#[case::bytes(StreamItem::Bytes(Bytes::from_static(b"event: ping\n\n")))]
#[case::text(StreamItem::Text("data: oops".to_owned()))]
fn stream_generator_items_come_back_from_the_guardrails_as_they_went_in(#[case] item: StreamItem) {
    let ends = crossing();
    let entered = ends.inbound(Ok(item.clone())).unwrap();
    assert_eq!(ends.outbound(Ok(entered)).unwrap(), item);
}

#[test]
fn stream_generator_a_guardrail_dict_comes_back_as_a_plain_chunk() {
    let ends = crossing();
    let dict = GuardItem::Json(GuardrailValue::Object(
        serde_json::from_str(r#"{"id":"own"}"#).unwrap(),
    ));
    assert_eq!(
        ends.outbound(Ok(dict)).unwrap(),
        chunk(ChunkKind::Plain, r#"{"id":"own"}"#, "{}")
    );
}

#[test]
fn stream_generator_a_dict_takes_the_kind_of_the_latest_chunk() {
    let ends = crossing();
    let _first = ends
        .inbound(Ok(chunk(ChunkKind::ModelStream, "{}", "{}")))
        .unwrap();
    let _second = ends
        .inbound(Ok(chunk(ChunkKind::Event, "{}", "{}")))
        .unwrap();
    let dict = GuardItem::Json(GuardrailValue::Object(
        serde_json::from_str(r#"{"id":"own"}"#).unwrap(),
    ));
    assert_eq!(
        ends.outbound(Ok(dict)).unwrap(),
        chunk(ChunkKind::Event, r#"{"id":"own"}"#, "{}")
    );
}

#[rstest]
#[case::list(GuardrailValue::Array(vec![GuardrailValue::SignedInteger(1)]), "[1]")]
#[case::null(GuardrailValue::Null, "null")]
fn stream_generator_other_json_from_the_guardrails_is_a_failure(
    #[case] value: GuardrailValue,
    #[case] named: &str,
) {
    let returned = crossing().outbound(Ok(GuardItem::Json(value))).unwrap_err();
    assert_eq!(returned.kind, FailureKind::Other);
    assert!(returned.message.contains(named), "{}", returned.message);
}

#[test]
fn stream_generator_a_provider_failure_keeps_its_status_through_the_guardrails() {
    let ends = crossing();
    let upstream = ends
        .inbound(Err(failure("rate limited", Some(429))))
        .unwrap_err();
    assert_eq!(
        upstream,
        UpstreamError {
            message: "rate limited".to_owned()
        }
    );
    let returned = ends
        .outbound(Err(StreamWrapError::from(upstream)))
        .unwrap_err();
    assert_eq!(returned, failure("rate limited", Some(429)));
}

#[test]
fn stream_generator_a_guardrail_error_keeps_only_its_message() {
    let ends = crossing();
    let _upstream = ends
        .inbound(Err(failure("rate limited", Some(429))))
        .unwrap_err();
    let blocked = StreamWrapError::from(ProxyHookError::Other("blocked".to_owned()));
    let returned = ends.outbound(Err(blocked)).unwrap_err();
    assert_eq!(returned.message, "blocked");
    assert_eq!(returned.kind, FailureKind::Other);
    assert_eq!(returned.status_code, None);
    assert_eq!(returned.error_type, FailureType::Missing);
}

fn proxy_error(code: ExceptionCode, param: Option<&str>) -> ProxyHookError {
    ProxyHookError::from(ProxyException::new(ProxyExceptionInit {
        message: "denied".to_owned(),
        error_type: "auth_error".to_owned(),
        param: param.map(str::to_owned),
        code,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

#[rstest]
#[case::http(
    ProxyHookError::Http { status: 403, detail: "forbidden".to_owned() },
    ("forbidden", FailureKind::Http, Some(403), FailureType::Missing, FailureParam::Missing)
)]
#[case::guardrail(
    ProxyHookError::GuardrailRaised { message: "blocked".to_owned(), guardrail_name: None, status: 400, blocked_content: true },
    ("blocked", FailureKind::Other, Some(400), FailureType::Missing, FailureParam::Missing)
)]
#[case::proxy(
    proxy_error(ExceptionCode::Status(401), Some("key")),
    ("denied", FailureKind::Other, None, FailureType::Text("auth_error".to_owned()), FailureParam::Text("key".to_owned()))
)]
#[case::proxy_without_param(
    proxy_error(ExceptionCode::Absent, None),
    ("denied", FailureKind::Other, None, FailureType::Text("auth_error".to_owned()), FailureParam::Null)
)]
#[case::other(
    ProxyHookError::Other("broken".to_owned()),
    ("broken", FailureKind::Other, None, FailureType::Missing, FailureParam::Missing)
)]
fn stream_generator_hook_errors_become_stream_failures(
    #[case] error: ProxyHookError,
    #[case] expected: (&str, FailureKind, Option<u16>, FailureType, FailureParam),
) {
    let returned = hook_failure(&error);
    let (message, kind, status_code, error_type, param) = expected;
    assert_eq!(returned.message, message);
    assert_eq!(returned.kind, kind);
    assert_eq!(returned.status_code, status_code);
    assert_eq!(returned.error_type, error_type);
    assert_eq!(returned.param, param);
}
