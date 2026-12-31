use super::{
    ASK, AsyncAnswer, CacheParams, Mode, PATH, Script, Status, drain_tasks, fixture, hooked_app,
    install, logging, posted, probe, router_completion, upstream,
};
use rstest::rstest;
use std::sync::atomic::Ordering;
use tower::ServiceExt as _;

#[rstest]
#[case::converted(Mode::Stream, "", "second")]
#[case::mock(Mode::Skip, r#""mock_response":"hello","#, "hello")]
#[tokio::test]
async fn stream_router_converts_reply(
    #[case] mode: Mode,
    #[case] extra: &str,
    #[case] expected: &str,
) {
    let test = fixture(Status::OK, false).await;
    let router = router_completion(&test.state).unwrap().completion;
    probe(&test.state, mode);
    let body = ASK.replacen('{', &format!(r#"{{"stream":true,{extra}"#), 1);
    let request = serde_json::from_str(&body).unwrap();
    let answer = router
        .acompletion(request, Some(&logging(0.0_f64)), None)
        .await
        .unwrap();
    let AsyncAnswer::Stream(mut result) = answer else {
        panic!("expected stream")
    };
    let mut frames = String::new();
    while let Some(chunk) = result.next_chunk().await.unwrap() {
        frames.push_str(&serde_json::to_string(&chunk).unwrap());
    }
    assert!(
        frames.contains("delta") && frames.contains(expected),
        "{frames}"
    );
    result.close().await;
    if matches!(mode, Mode::Skip) {
        assert!(test.sent.lock().unwrap().is_empty());
    }
    drain_tasks(&test.state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_replays_cached_chat() {
    let test = fixture(Status::OK, false).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    let previous = test
        .state
        .shared
        .cache_reinit
        .init_cache_usage(&params)
        .unwrap();
    assert!(previous.is_none());
    let hook = probe(&test.state, Mode::Stream);
    let body = ASK.replacen('{', r#"{"caching":true,"stream":false,"#, 1);
    let first = test.read(PATH, &body, Status::OK).await;
    assert!(
        first.contains("first") && first.contains(r#""model":"routed""#),
        "{first}"
    );
    test.state.shared.cache_writes.wait_idle().await;
    let raw = body.replacen(
        '{',
        r#"{"metadata":{"_complexity_router_return_raw_model_name":true},"#,
        1,
    );
    let cached = test.read(PATH, &raw, Status::OK).await;
    assert!(cached.contains(r#""model":"gpt-4o-mini""#), "{cached}");
    let ask = body.replace("false", "true");
    let reply = test.post(PATH, &ask, Status::OK).await;
    assert!(
        reply.contains("first") && reply.contains("[DONE]"),
        "{reply}"
    );
    assert_eq!(test.sent.lock().unwrap().len(), 1);
    assert_eq!(hook.successes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chat_malformed_provider_reply() {
    let provider = upstream(
        "200 OK",
        r#"{"type":"message","role":"assistant","id":"msg_a","model":"claude-sonnet-4-20250514","usage":{"input_tokens":2,"output_tokens":1}}"#,
    );
    let (app, state, _logging) =
        hooked_app("anthropic/claude-sonnet-4-20250514", provider.address, "").await;
    let hook = install(&state, Script::Listen);
    let response = app.oneshot(posted(PATH, ASK)).await.unwrap();
    assert_eq!(response.status(), Status::INTERNAL_SERVER_ERROR);
    provider.finish().unwrap();
    assert_eq!(hook.failures.lock().unwrap().len(), 1);
    drain_tasks(&state).await;
}
