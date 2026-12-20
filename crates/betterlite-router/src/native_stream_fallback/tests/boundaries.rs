use std::future::Future;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::support::{
    MODEL, Scene, api_error, class_of, content_delta, content_policy, content_start, failure,
    gateway_verdict, hidden, kwargs, list, message_stop, ok, ping, plain, provider_error,
    rate_limit, refusal, refusal_without_details, run, start, text, wrapped,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_observations::error_info::fallback_error_info;
use crate::native_stream_fallback::NativeStreamFallbackError;

// A non-retriable raise propagates unchanged, and the lifecycle it held never reaches the client.
pub(super) async fn non_retriable_raised_error_drops_the_held_lifecycle() {
    let scene = Scene::new().primary(vec![Ok(start()), Err(plain(api_error("bad", 400)))]);
    let outcome = run(&scene).await;
    assert!(outcome.frames.is_empty());
    assert_eq!(class_of(&outcome), &api_error("bad", 400));
    let info = fallback_error_info(class_of(&outcome));
    assert_eq!(info.error_type, "None");
    assert_eq!(info.code.as_deref(), Some("400"));
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
}

// 429 and every 5xx fall back; the rest of the client-error range propagates with its own status.
pub(super) async fn raised_status_edges_select_fallback_or_error() {
    for status in [400_u16, 401, 499] {
        let scene = Scene::new().primary(vec![Err(plain(api_error("bad", status)))]);
        let outcome = run(&scene).await;
        assert!(
            outcome.launches.is_empty(),
            "status {status} must not fall back"
        );
        assert_eq!(class_of(&outcome).metadata().status_code, status);
    }
    for status in [429_u16, 500, 503] {
        let scene = Scene::new()
            .primary(vec![Err(plain(api_error("bad", status)))])
            .fallback(ok(vec![message_stop()]));
        let outcome = run(&scene).await;
        assert_eq!(outcome.launches.len(), 1, "status {status} must fall back");
        assert_eq!(outcome.texts(), [text(&message_stop())]);
    }
}

// A non-retriable error frame is forwarded with the lifecycle held before it; a retriable one falls back.
pub(super) async fn error_frame_status_edges_forward_or_fall_back() {
    let client = provider_error("invalid_request_error", "bad");
    let scene = Scene::new().primary(ok(vec![start(), client.clone()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&start()), text(&client)]);
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());

    let limited = provider_error("rate_limit_error", "slow down");
    let retried_scene = Scene::new()
        .primary(ok(vec![start(), limited]))
        .fallback(ok(vec![message_stop()]));
    let retried = run(&retried_scene).await;
    assert_eq!(retried.texts(), [text(&message_stop())]);
    let ErrorClass::MidStreamFallback(details) = &retried.launches[0].failure else {
        panic!("the detected error frame is wrapped for the walk");
    };
    assert_eq!(details.original_status.0, 429);
}

// A forwarded client error leaves no trace in the buffer: the next error frame is judged on its own.
pub(super) async fn a_forwarded_client_error_does_not_poison_the_next_error() {
    let client = provider_error("invalid_request_error", "bad");
    let limited = provider_error("overloaded_error", "busy");
    let scene = Scene::new()
        .primary(ok(vec![start(), client.clone(), limited]))
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [text(&start()), text(&client), text(&message_stop())]
    );
    assert_eq!(outcome.launches.len(), 1);
    let ErrorClass::MidStreamFallback(details) = &outcome.launches[0].failure else {
        panic!("the retriable frame alone is wrapped for the walk");
    };
    assert_eq!(details.original_status.0, 503);
}

// Neither the gateway's verdict frame nor a refusal after content is a failure: both reach the client.
pub(super) async fn a_verdict_or_post_content_refusal_is_forwarded() {
    let verdict = gateway_verdict();
    let scene = Scene::new().primary(ok(vec![start(), verdict.clone(), message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [text(&start()), text(&verdict), text(&message_stop()),]
    );
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());

    let stop_frame = refusal();
    let after_content = Scene::new()
        .refusal_available()
        .primary(ok(vec![content_delta("hi"), stop_frame.clone()]));
    let forwarded = run(&after_content).await;
    assert_eq!(
        forwarded.texts(),
        [text(&content_delta("hi")), text(&stop_frame)]
    );
    assert!(forwarded.error.is_none());
    assert!(forwarded.launches.is_empty());
}

// Once content committed the primary, a provider error frame is forwarded verbatim instead of falling back.
pub(super) async fn committed_provider_error_is_forwarded() {
    let error_frame = provider_error("overloaded_error", "busy");
    let scene = Scene::new().primary(ok(vec![
        start(),
        content_delta("hi"),
        error_frame.clone(),
        message_stop(),
    ]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&start()),
            text(&content_delta("hi")),
            text(&error_frame),
            text(&message_stop()),
        ]
    );
    assert!(outcome.launches.is_empty());
}

// After content committed the primary, even a retriable plain raise propagates and the delivered content stays.
pub(super) async fn plain_raise_after_content_propagates() {
    let scene = Scene::new().primary(vec![
        Ok(content_delta("hi")),
        Err(plain(api_error("bad", 500))),
    ]);
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&content_delta("hi"))]);
    assert_eq!(class_of(&outcome), &api_error("bad", 500));
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
}

// A bridge envelope that never reached its first chunk flushes the held lifecycle; after content it only raises.
pub(super) async fn decline_raises_the_original_before_or_after_content() {
    let before = Scene::new().primary(vec![
        Ok(start()),
        Err(failure(rate_limit("busy"), "", false)),
    ]);
    let flushed = run(&before).await;
    assert_eq!(flushed.texts(), [text(&start())]);
    assert_eq!(class_of(&flushed), &rate_limit("busy"));
    assert!(flushed.launches.is_empty());
    assert_eq!(flushed.closes, ["primary"]);

    let after = Scene::new().primary(vec![
        Ok(start()),
        Ok(content_delta("hi")),
        Err(failure(rate_limit("busy"), "hi", false)),
    ]);
    let raised = run(&after).await;
    assert_eq!(raised.texts(), [text(&start()), text(&content_delta("hi"))]);
    assert_eq!(class_of(&raised), &rate_limit("busy"));
    assert!(raised.launches.is_empty());
}

// The pre-first-chunk flag, not the generated text, decides whether the envelope may fall back.
pub(super) async fn generated_content_with_pre_first_chunk_still_falls_back() {
    let scene = Scene::new()
        .primary(vec![Err(failure(rate_limit("busy"), "partial", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&message_stop())]);
    assert_eq!(outcome.launches.len(), 1);
    let ErrorClass::MidStreamFallback(details) = &outcome.launches[0].failure else {
        panic!("the bridge envelope reaches the walk unchanged");
    };
    assert_eq!(details.generated_content, "partial");
    assert!(details.is_pre_first_chunk);
}

// The cap counts the frames already held: at 199 the error still falls back, at 200 the cap commits first.
pub(super) async fn buffer_cap_decides_whether_an_error_falls_back() {
    let error_frame = provider_error("overloaded_error", "busy");
    let mut below_cap = Vec::new();
    for _ in 0..199_usize {
        below_cap.push(Ok(content_start()));
    }
    below_cap.push(Ok(error_frame.clone()));
    let scene = Scene::new()
        .primary(below_cap)
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&message_stop())]);
    assert_eq!(outcome.launches.len(), 1);

    let mut at_cap = Vec::new();
    for _ in 0..200_usize {
        at_cap.push(Ok(content_start()));
    }
    at_cap.push(Ok(error_frame.clone()));
    let capped_scene = Scene::new().primary(at_cap);
    let capped = run(&capped_scene).await;
    let texts = capped.texts();
    assert_eq!(texts.len(), 201);
    assert_eq!(texts[200], text(&error_frame));
    assert!(capped.launches.is_empty());
}

// Pings are forwarded live and never buffered, so they cannot push the stream over the cap.
pub(super) async fn live_pings_never_consume_the_buffer_cap() {
    let mut steps = Vec::new();
    for _ in 0..200_usize {
        steps.push(Ok(ping()));
    }
    steps.push(Ok(content_start()));
    steps.push(Ok(provider_error("overloaded_error", "busy")));
    let scene = Scene::new()
        .primary(steps)
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    let texts = outcome.texts();
    assert_eq!(texts.len(), 201);
    assert!(texts[..200].iter().all(|frame| frame == &text(&ping())));
    assert_eq!(texts[200], text(&message_stop()));
    assert_eq!(outcome.launches.len(), 1);
}

// A refusal is held when it has stop_details but no content-policy target, and when it has a target but no details.
pub(super) async fn refusals_that_cannot_fall_back_are_held() {
    let blocked = refusal();
    let no_target = Scene::new().primary(ok(vec![start(), blocked.clone()]));
    let held = run(&no_target).await;
    assert_eq!(held.texts(), [text(&start()), text(&blocked)]);
    assert!(held.error.is_none());
    assert!(held.launches.is_empty());

    let stop_frame = refusal_without_details();
    let no_details = Scene::new()
        .refusal_available()
        .primary(ok(vec![stop_frame.clone()]));
    let plain = run(&no_details).await;
    assert_eq!(plain.texts(), [text(&stop_frame)]);
    assert!(plain.launches.is_empty());
}

// An error event in the window wins over a refusal frame: the refusal gate is skipped once an error was parsed.
pub(super) async fn an_error_event_precedes_a_refusal_in_the_window() {
    let mut combined = refusal();
    combined.extend_from_slice(&provider_error("overloaded_error", "busy"));
    let scene = Scene::new()
        .refusal_available()
        .primary(ok(vec![combined]))
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&message_stop())]);
    assert_eq!(outcome.launches.len(), 1);
    let ErrorClass::MidStreamFallback(details) = &outcome.launches[0].failure else {
        panic!("the provider error decides the walk, not the refusal frame beside it");
    };
    assert_eq!(details.original_status.0, 503);
}

// A transport can split one data line, so the error is detected on the held frames plus the current chunk.
pub(super) async fn a_split_error_frame_is_detected_across_chunks() {
    let first =
        b"event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"overloaded_er".to_vec();
    let second = b"ror\", \"message\": \"busy\"}}\n\n".to_vec();
    let scene = Scene::new()
        .primary(vec![Ok(first), Ok(second)])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&message_stop())]);
    assert_eq!(outcome.launches.len(), 1);
}

// A chunk can end inside a multi-byte character; the complete frames before it are still detected.
pub(super) async fn partial_multibyte_tail_keeps_the_detected_frame() {
    let partial = b"event: ping\ndata: {\"type\": \"ping\", \"note\": \"\xC3";
    let mut error_window = provider_error("overloaded_error", "busy");
    error_window.extend_from_slice(partial);
    let error_scene = Scene::new()
        .primary(vec![Ok(error_window)])
        .fallback(ok(vec![message_stop()]));
    let error_outcome = run(&error_scene).await;
    assert_eq!(error_outcome.texts(), [text(&message_stop())]);
    assert_eq!(error_outcome.launches.len(), 1);

    let mut refusal_window = refusal();
    refusal_window.extend_from_slice(partial);
    let refusal_scene = Scene::new()
        .refusal_available()
        .primary(vec![Ok(refusal_window)])
        .fallback(ok(vec![message_stop()]));
    let refusal_outcome = run(&refusal_scene).await;
    assert_eq!(refusal_outcome.texts(), [text(&message_stop())]);
    assert_eq!(refusal_outcome.launches.len(), 1);
    assert!(matches!(
        &refusal_outcome.launches[0].failure,
        ErrorClass::ContentPolicyViolation(_)
    ));
}

// A fallback that fails while launching or mid-flight surfaces the original exception it wrapped.
pub(super) async fn fallback_failures_raise_the_original_error() {
    let launch = Scene::new()
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback_failure(failure(rate_limit("fallback broke"), "", true));
    let failed_launch = run(&launch).await;
    assert!(failed_launch.frames.is_empty());
    assert_eq!(class_of(&failed_launch), &rate_limit("fallback broke"));
    assert_eq!(failed_launch.launches.len(), 1);
    assert_eq!(failed_launch.closes, ["primary"]);

    let stream = Scene::new()
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(vec![
            Ok(message_stop()),
            Err(failure(rate_limit("fallback broke"), "", false)),
        ]);
    let failed_stream = run(&stream).await;
    assert_eq!(failed_stream.texts(), [text(&message_stop())]);
    assert_eq!(class_of(&failed_stream), &rate_limit("fallback broke"));
    assert_eq!(failed_stream.closes, ["fallback", "primary"]);
}

// A metadata bucket that is not an object fails the preparation instead of being coerced.
pub(super) async fn malformed_router_metadata_is_typed() {
    let mut request = kwargs();
    request.insert(
        String::from("litellm_metadata"),
        Json::Text(String::from("bad")),
    );
    let scene =
        Scene::new()
            .request(request)
            .primary(vec![Err(failure(rate_limit("busy"), "", true))]);
    let outcome = run(&scene).await;
    let Some(NativeStreamFallbackError::Preparation(FallbackError::InvalidField {
        field,
        expected,
    })) = outcome.error.as_ref()
    else {
        panic!("a malformed metadata bucket is typed");
    };
    assert_eq!(field, "litellm_metadata");
    assert_eq!(*expected, "an object");
    assert!(outcome.frames.is_empty());
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
}

// The launch carries the disable and fallback-error flags the walk resolves, from the request and its metadata.
pub(super) async fn disable_fallbacks_flag_reaches_the_launch() {
    let mut raw_request = kwargs();
    raw_request.insert(String::from("disable_fallbacks"), Json::Bool(true));
    let raw_scene = Scene::new()
        .request(raw_request)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let raw_outcome = run(&raw_scene).await;
    assert!(raw_outcome.launches[0].disable_fallbacks);

    let mut metadata_request = kwargs();
    metadata_request.insert(
        String::from("litellm_metadata"),
        Json::Object(JsonObject::from([(
            String::from("_disable_fallbacks"),
            Json::Bool(true),
        )])),
    );
    let metadata_scene = Scene::new()
        .request(metadata_request)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let metadata_outcome = run(&metadata_scene).await;
    assert!(metadata_outcome.launches[0].disable_fallbacks);

    let mut errors_request = kwargs();
    errors_request.insert(String::from("include_fallback_errors"), Json::Bool(true));
    let errors_scene = Scene::new()
        .request(errors_request)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let errors_outcome = run(&errors_scene).await;
    assert!(errors_outcome.launches[0].include_fallback_errors);
}

// An explicit null in the request overrides the configured chain rather than falling through to it.
pub(super) async fn null_request_chain_overrides_the_configured_one() {
    let mut request = kwargs();
    request.insert(String::from("content_policy_fallbacks"), Json::Null);
    let scene = Scene::new()
        .chains(Json::Null, Json::Null, list(&["configured-policy"]))
        .request(request)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.launches[0].content_policy_fallbacks, Json::Null);
}

// merge_fallback_hidden_params keeps a header value the string rewrite never sees.
pub(super) async fn non_text_fallback_headers_survive_the_merge() {
    let fallback_hidden: JsonObject = serde_json::from_str(
        r#"{"model_id": "dep-fallback", "additional_headers": {"x-fallback": "2", "x-retries": 3}}"#,
    )
    .unwrap();
    let scene = Scene::new()
        .wrapper_hidden(hidden("dep-primary", &[("x-primary", "1")]))
        .fallback_hidden(fallback_hidden)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    let Some(Json::Object(headers)) = outcome.identity.hidden.get("additional_headers") else {
        panic!("the merge keeps an additional_headers object");
    };
    assert_eq!(
        headers.get("x-primary"),
        Some(&Json::Text(String::from("1")))
    );
    assert_eq!(
        headers.get("x-fallback"),
        Some(&Json::Text(String::from("2")))
    );
    assert!(matches!(
        headers.get("x-retries"),
        Some(Json::Number(number)) if number.as_u64() == Some(3)
    ));
}

// The content-policy dispatch branch matches the trigger's own type, so the refusal envelope is unwrapped.
pub(super) async fn content_policy_envelope_is_unwrapped_for_the_walk() {
    let scene = Scene::new()
        .primary(vec![Err(wrapped(content_policy("blocked")))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.launches.len(), 1);
    assert!(matches!(
        &outcome.launches[0].failure,
        ErrorClass::ContentPolicyViolation(_)
    ));
}

// A raised error ends the iterator: the next call answers like an exhausted generator, and close is idempotent.
pub(super) async fn cancellation_after_an_error_ends_the_stream() {
    let scene = Scene::new().primary(vec![Err(plain(api_error("bad", 400)))]);
    let mut service = scene.build();
    let error = service.next().await.unwrap_err();
    assert!(matches!(&error, NativeStreamFallbackError::Raised { .. }));
    assert!(service.next().await.unwrap().is_none());
    service.close().await;
    service.close().await;
    assert_eq!(scene.log.entries(), ["primary"]);
}

// A primary with nothing to serve closes cleanly and yields no frame.
pub(super) async fn empty_primary_ends_the_walk() {
    let scene = Scene::new();
    let outcome = run(&scene).await;
    assert!(outcome.frames.is_empty());
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
    assert_eq!(outcome.identity.model.as_deref(), Some(MODEL));
}

#[rstest]
#[case::non_retriable_raised_error_drops_the_held_lifecycle(
    non_retriable_raised_error_drops_the_held_lifecycle()
)]
#[case::raised_status_edges_select_fallback_or_error(raised_status_edges_select_fallback_or_error())]
#[case::error_frame_status_edges_forward_or_fall_back(
    error_frame_status_edges_forward_or_fall_back()
)]
#[case::a_forwarded_client_error_does_not_poison_the_next_error(
    a_forwarded_client_error_does_not_poison_the_next_error()
)]
#[case::a_verdict_or_post_content_refusal_is_forwarded(
    a_verdict_or_post_content_refusal_is_forwarded()
)]
#[case::committed_provider_error_is_forwarded(committed_provider_error_is_forwarded())]
#[case::plain_raise_after_content_propagates(plain_raise_after_content_propagates())]
#[case::decline_raises_the_original_before_or_after_content(
    decline_raises_the_original_before_or_after_content()
)]
#[case::generated_content_with_pre_first_chunk_still_falls_back(
    generated_content_with_pre_first_chunk_still_falls_back()
)]
#[case::buffer_cap_decides_whether_an_error_falls_back(
    buffer_cap_decides_whether_an_error_falls_back()
)]
#[case::live_pings_never_consume_the_buffer_cap(live_pings_never_consume_the_buffer_cap())]
#[case::refusals_that_cannot_fall_back_are_held(refusals_that_cannot_fall_back_are_held())]
#[case::an_error_event_precedes_a_refusal_in_the_window(
    an_error_event_precedes_a_refusal_in_the_window()
)]
#[case::a_split_error_frame_is_detected_across_chunks(
    a_split_error_frame_is_detected_across_chunks()
)]
#[case::partial_multibyte_tail_keeps_the_detected_frame(
    partial_multibyte_tail_keeps_the_detected_frame()
)]
#[case::fallback_failures_raise_the_original_error(fallback_failures_raise_the_original_error())]
#[case::malformed_router_metadata_is_typed(malformed_router_metadata_is_typed())]
#[case::disable_fallbacks_flag_reaches_the_launch(disable_fallbacks_flag_reaches_the_launch())]
#[case::null_request_chain_overrides_the_configured_one(
    null_request_chain_overrides_the_configured_one()
)]
#[case::non_text_fallback_headers_survive_the_merge(non_text_fallback_headers_survive_the_merge())]
#[case::content_policy_envelope_is_unwrapped_for_the_walk(
    content_policy_envelope_is_unwrapped_for_the_walk()
)]
#[case::cancellation_after_an_error_ends_the_stream(cancellation_after_an_error_ends_the_stream())]
#[case::empty_primary_ends_the_walk(empty_primary_ends_the_walk())]
#[tokio::test]
async fn native_stream_fallback_boundaries<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
