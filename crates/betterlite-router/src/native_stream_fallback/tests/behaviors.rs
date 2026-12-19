use std::future::Future;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{
    FALLBACK_MODEL, MODEL, Scene, content_delta, content_start, failure, hidden, kwargs, list,
    message_delta, message_start, message_stop, ok, ping, plain, provider_error, rate_limit,
    refusal, run, start, synthesized_response, text,
};

// Lifecycle frames wait while a fallback can still take over, then replay ahead of the first content.
pub(super) async fn held_lifecycle_flushes_before_content() {
    let scene = Scene::new().primary(ok(vec![
        start(),
        content_start(),
        content_delta("hello"),
        message_delta(5),
        message_stop(),
    ]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&start()),
            text(&content_start()),
            text(&content_delta("hello")),
            text(&message_delta(5)),
            text(&message_stop()),
        ]
    );
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
    assert_eq!(outcome.identity.model.as_deref(), Some(MODEL));
    assert!(!outcome.identity.adopted);
}

// A keepalive carries no lifecycle, so it reaches the client while frames sit held behind it.
pub(super) async fn ping_passes_live_behind_held_lifecycle() {
    let scene = Scene::new().primary(ok(vec![
        start(),
        ping(),
        content_start(),
        content_delta("hi"),
    ]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&ping()),
            text(&start()),
            text(&content_start()),
            text(&content_delta("hi")),
        ]
    );
    assert!(outcome.launches.is_empty());
}

// A primary that never produces content still delivers the lifecycle it held.
pub(super) async fn held_frames_flush_at_a_clean_end() {
    let scene = Scene::new().primary(ok(vec![start(), content_start()]));
    let outcome = run(&scene).await;
    assert_eq!(outcome.texts(), [text(&start()), text(&content_start())]);
    assert!(outcome.error.is_none());
    assert_eq!(outcome.closes, ["primary"]);
}

// A retriable provider error frame holds no lifecycle hostage: the fallback replaces the held frames.
pub(super) async fn provider_error_frame_falls_back() {
    let steps = ok(vec![
        message_start(FALLBACK_MODEL, 2),
        message_delta(1),
        message_stop(),
    ]);
    let scene = Scene::new()
        .fallback_model(FALLBACK_MODEL)
        .primary(vec![
            Ok(start()),
            Ok(provider_error("overloaded_error", "busy")),
        ])
        .fallback(steps);
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&message_start(FALLBACK_MODEL, 2)),
            text(&message_delta(1)),
            text(&message_stop()),
        ]
    );
    assert!(outcome.error.is_none());
    assert_eq!(outcome.launches.len(), 1);
    let ErrorClass::MidStreamFallback(details) = &outcome.launches[0].failure else {
        panic!("a detected error frame triggers the mid-stream envelope");
    };
    assert_eq!(details.original_status.0, 503);
    assert!(details.is_pre_first_chunk);
    assert_eq!(outcome.closes, ["fallback", "primary"]);
    assert_eq!(outcome.identity.model.as_deref(), Some(FALLBACK_MODEL));
    assert!(outcome.identity.adopted);
}

// A bridge envelope and a plain retriable raise both fall back before any content reaches the client.
pub(super) async fn pre_content_failures_fall_back() {
    let bridge = Scene::new()
        .fallback_model(FALLBACK_MODEL)
        .primary(vec![
            Ok(start()),
            Err(failure(rate_limit("busy"), "", true)),
        ])
        .fallback(ok(vec![message_start(FALLBACK_MODEL, 12), message_stop()]));
    let bridged = run(&bridge).await;
    let bridge_texts = [
        text(&message_start(FALLBACK_MODEL, 12)),
        text(&message_stop()),
    ];
    assert_eq!(bridged.texts(), bridge_texts);
    assert_eq!(bridged.launches.len(), 1);
    let ErrorClass::MidStreamFallback(bridge_details) = &bridged.launches[0].failure else {
        panic!("the bridge failure is already the mid-stream envelope");
    };
    assert_eq!(bridge_details.original_status.0, 429);
    assert_eq!(bridged.closes, ["fallback", "primary"]);

    let raised = Scene::new()
        .fallback_model(FALLBACK_MODEL)
        .primary(vec![Err(plain(rate_limit("busy")))])
        .fallback(ok(vec![message_start(FALLBACK_MODEL, 1), message_stop()]));
    let wrapped = run(&raised).await;
    let wrapped_texts = [
        text(&message_start(FALLBACK_MODEL, 1)),
        text(&message_stop()),
    ];
    assert_eq!(wrapped.texts(), wrapped_texts);
    assert_eq!(wrapped.launches.len(), 1);
    let ErrorClass::MidStreamFallback(raise_details) = &wrapped.launches[0].failure else {
        panic!("the raised error is wrapped before the walk sees it");
    };
    assert_eq!(raise_details.original_status.0, 429);
    assert!(raise_details.is_pre_first_chunk);
}

// Messages never combines the attempts' usage: the surviving stream's own final usage reaches the client.
pub(super) async fn fallback_usage_reaches_the_client() {
    let usage = message_delta(7);
    let scene = Scene::new()
        .fallback_model(FALLBACK_MODEL)
        .primary(vec![
            Ok(message_start(MODEL, 11)),
            Err(failure(rate_limit("busy"), "", true)),
        ])
        .fallback(ok(vec![
            message_start(FALLBACK_MODEL, 11),
            usage.clone(),
            message_stop(),
        ]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&message_start(FALLBACK_MODEL, 11)),
            text(&usage),
            text(&message_stop()),
        ]
    );
    assert!(outcome.texts()[1].contains("\"output_tokens\": 7"));
    assert!(
        !outcome
            .texts()
            .iter()
            .any(|frame| frame.contains(&text(&message_start(MODEL, 11))))
    );
}

// A fallback that resolves to a whole response becomes the SSE lifecycle a real stream would have sent.
pub(super) async fn non_streaming_fallback_is_synthesized() {
    let scene = Scene::new()
        .primary(vec![
            Ok(start()),
            Err(failure(rate_limit("busy"), "", true)),
        ])
        .non_streaming(synthesized_response());
    let outcome = run(&scene).await;
    let texts = outcome.texts();
    assert_eq!(texts.len(), 6);
    assert!(texts[0].starts_with("event: message_start\n"));
    assert!(texts[0].contains("\"output_tokens\": 0"));
    assert!(texts[2].contains("\"text\": \"hi\""));
    assert!(texts[4].starts_with("event: message_delta\n"));
    assert!(texts[4].contains("\"output_tokens\": 2"));
    assert!(texts[5].starts_with("event: message_stop\n"));
    assert!(outcome.error.is_none());
    assert_eq!(outcome.closes, ["primary"]);
    assert_eq!(outcome.identity.model, None);
    assert!(outcome.identity.adopted);
    assert_eq!(outcome.identity.hidden, hidden("dep-fallback", &[]));
}

// A safeguard refusal falls back only when a content-policy target exists, and the walk sees the refusal itself.
pub(super) async fn refusal_falls_back_to_the_content_policy_target() {
    let scene = Scene::new()
        .refusal_available()
        .fallback_model(FALLBACK_MODEL)
        .primary(vec![Ok(start()), Ok(refusal())])
        .fallback(ok(vec![message_start(FALLBACK_MODEL, 1), message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&message_start(FALLBACK_MODEL, 1)),
            text(&message_stop()),
        ]
    );
    assert_eq!(outcome.launches.len(), 1);
    let ErrorClass::ContentPolicyViolation(details) = &outcome.launches[0].failure else {
        panic!("the content-policy dispatch branch matches the refusal's own exception");
    };
    assert_eq!(
        details.message,
        "Anthropic safeguard refusal (category: cyber)."
    );
}

// The adopted source's hidden params replace the failed attempt's, and the complexity headers it did not send drop.
pub(super) async fn fallback_hidden_params_merge_the_adoption() {
    let complexity = "x-litellm-complexity-router-tier";
    let scene = Scene::new()
        .wrapper_hidden(hidden(
            "dep-primary",
            &[("x-primary", "1"), (complexity, "old")],
        ))
        .fallback_hidden(hidden("dep-fallback", &[("x-fallback", "2")]))
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.identity.hidden,
        hidden("dep-fallback", &[("x-primary", "1"), ("x-fallback", "2")])
    );
    assert!(outcome.identity.adopted);
}

// The launch re-enters the walk with this request's chain, its router metadata and this module's entry point.
pub(super) async fn launch_carries_the_request_chain() {
    let mut request = kwargs();
    request.insert(String::from("fallbacks"), list(&["request-fallback"]));
    let scene = Scene::new()
        .chains(list(&["configured-fallback"]), Json::Null, Json::Null)
        .request(request)
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    let launch = &outcome.launches[0];
    assert_eq!(launch.fallbacks, list(&["request-fallback"]));
    assert_eq!(launch.context_window_fallbacks, Json::Null);
    assert_eq!(launch.model_group, MODEL);
    assert_eq!(
        launch.kwargs.get("original_function"),
        Some(&Json::Text(String::from(
            "_ageneric_api_call_with_fallbacks_anthropic_messages_attempt"
        )))
    );
    let Some(Json::Object(metadata)) = launch.kwargs.get("litellm_metadata") else {
        panic!("the launch carries the router metadata bucket");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(MODEL.to_owned()))
    );
    assert!(!launch.disable_fallbacks);
    assert!(!launch.include_fallback_errors);
}

// A request that carries no chain of its own launches with the router's configured chains.
pub(super) async fn configured_chains_reach_the_launch() {
    let scene = Scene::new()
        .chains(
            list(&["configured-fallback"]),
            list(&["configured-context"]),
            list(&["configured-policy"]),
        )
        .primary(vec![Err(failure(rate_limit("busy"), "", true))])
        .fallback(ok(vec![message_stop()]));
    let outcome = run(&scene).await;
    let launch = &outcome.launches[0];
    assert_eq!(launch.fallbacks, list(&["configured-fallback"]));
    assert_eq!(
        launch.context_window_fallbacks,
        list(&["configured-context"])
    );
    assert_eq!(
        launch.content_policy_fallbacks,
        list(&["configured-policy"])
    );
}

// With no fallback able to take over, every frame, pings and provider errors included, is forwarded live.
pub(super) async fn no_fallback_forwards_every_frame_live() {
    let error_frame = provider_error("overloaded_error", "busy");
    let scene = Scene::new().no_fallback().primary(ok(vec![
        start(),
        ping(),
        error_frame.clone(),
        message_stop(),
    ]));
    let outcome = run(&scene).await;
    assert_eq!(
        outcome.texts(),
        [
            text(&start()),
            text(&ping()),
            text(&error_frame),
            text(&message_stop()),
        ]
    );
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());
}

#[rstest]
#[case::held_lifecycle_flushes_before_content(held_lifecycle_flushes_before_content())]
#[case::ping_passes_live_behind_held_lifecycle(ping_passes_live_behind_held_lifecycle())]
#[case::held_frames_flush_at_a_clean_end(held_frames_flush_at_a_clean_end())]
#[case::provider_error_frame_falls_back(provider_error_frame_falls_back())]
#[case::pre_content_failures_fall_back(pre_content_failures_fall_back())]
#[case::fallback_usage_reaches_the_client(fallback_usage_reaches_the_client())]
#[case::non_streaming_fallback_is_synthesized(non_streaming_fallback_is_synthesized())]
#[case::refusal_falls_back_to_the_content_policy_target(
    refusal_falls_back_to_the_content_policy_target()
)]
#[case::fallback_hidden_params_merge_the_adoption(fallback_hidden_params_merge_the_adoption())]
#[case::launch_carries_the_request_chain(launch_carries_the_request_chain())]
#[case::configured_chains_reach_the_launch(configured_chains_reach_the_launch())]
#[case::no_fallback_forwards_every_frame_live(no_fallback_forwards_every_frame_live())]
#[tokio::test]
async fn native_stream_fallback_behaviors<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
