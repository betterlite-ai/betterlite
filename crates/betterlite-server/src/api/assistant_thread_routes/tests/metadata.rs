#![allow(
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "the scenario checks every header of one answer and the empty-call-id fallback, and rebuilds its calls, hooks and state per answer"
)]

use super::*;

#[tokio::test]
async fn thread_response_metadata() {
    let calls = Arc::new(ScriptedCalls::default());
    calls.push(reply(
        ThreadOutcome::Thread(Some(thread_record())),
        hidden(&[
            ("model_id", Value::String(String::from("deployment_a"))),
            ("cache_key", Value::String(String::from("cache_a"))),
            (
                "api_base",
                Value::String(String::from("https://provider.test/v1?key=secret")),
            ),
        ]),
    ));
    calls.push(reply(
        ThreadOutcome::Messages(Box::new(message_page())),
        hidden(&[
            ("model_id", Value::Null),
            ("cache_key", Value::String(String::new())),
            ("api_base", Value::Null),
        ]),
    ));
    let hooks = Arc::new(RecorderHooks::default());
    let state = route_state(
        Arc::clone(&calls) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::data(&[("litellm_call_id", text("call_123"))])),
        Arc::clone(&hooks),
        true,
    );
    let (status, headers, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        Some(recorded_region_auth()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header(&headers, "x-litellm-model-id"),
        Some(String::from("deployment_a"))
    );
    assert_eq!(
        header(&headers, "x-litellm-cache-key"),
        Some(String::from("cache_a"))
    );
    assert_eq!(
        header(&headers, "x-litellm-model-region"),
        Some(String::from("eu"))
    );
    assert_eq!(
        header(&headers, "x-litellm-model-api-base"),
        Some(String::from("https://provider.test/v1"))
    );
    assert_eq!(
        header(&headers, "x-litellm-version"),
        Some(String::from(env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(
        header(&headers, "x-litellm-call-id"),
        Some(String::from("call_123"))
    );
    assert_eq!(hooks.successes(), vec![String::from("call_123")]);
    assert!(hooks.failures().is_empty());

    let (status, headers, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        Some(recorded_region_auth()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "x-litellm-model-id"), None);
    assert_eq!(header(&headers, "x-litellm-cache-key"), None);
    assert_eq!(header(&headers, "x-litellm-model-api-base"), None);
    assert_eq!(
        header(&headers, "x-litellm-model-region"),
        Some(String::from("eu"))
    );

    // without a call id in the request data the success hook still runs, scheduled with an empty id
    let calls = Arc::new(ScriptedCalls::default());
    calls.push(reply(
        ThreadOutcome::Thread(Some(thread_record())),
        JsonMap::new(),
    ));
    let hooks = Arc::new(RecorderHooks::default());
    let state = route_state(
        Arc::clone(&calls) as Arc<dyn ThreadCalls>,
        Arc::new(TestPrepare::data(&[])),
        Arc::clone(&hooks),
        true,
    );
    let (status, _, _) = send(
        Arc::clone(&state),
        "GET",
        "/v1/threads/thread_a",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hooks.successes(), vec![String::new()]);
}
