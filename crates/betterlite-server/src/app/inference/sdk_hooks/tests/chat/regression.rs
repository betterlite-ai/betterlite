use super::{
    ASK, AsyncAnswer, CacheParams, Direct, Duration, ErrorClass, Mode, PATH, Script, Status,
    TcpListener, answer_text, drain_tasks, fixture, hooked_app, install, logging,
    messages_dispatch, posted, probe, router_completion, timeout, upstream,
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

#[rstest]
#[case::fixture("routed", "sk-test", "sk-test")]
#[case::opaque("alternate", "unmarked-value", "unmarked-value")]
#[case::pattern("routed", "sk-test", "sk-credential-echo-01234567890123456789")]
#[tokio::test]
async fn chat_failure_hides_credentials(
    #[case] model: &str,
    #[case] key: &str,
    #[case] secret: &str,
) {
    let error = format!(
        r#"{{"error":{{"message":"echo {secret}","type":"{secret}","param":"{secret}","code":"{secret}"}}}}"#
    );
    let provider = upstream("400 Bad Request", &error);
    let extra = format!(
        "  - model_name: alternate\n    litellm_params: {{model: openai/gpt-4o-mini, api_key: unmarked-value, api_base: 'http://{}/v1'}}\n",
        provider.address
    );
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", provider.address, &extra).await;
    let hook = install(&state, Script::Listen);
    let request = posted(PATH, &ASK.replace("routed", model));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), Status::BAD_REQUEST);
    let sent = provider.finish().unwrap();
    assert!(sent.head.contains(&format!("Bearer {key}\r\n")));
    drain_tasks(&state).await;
    let failures = hook.failures.lock().unwrap();
    let [failure @ ErrorClass::BadRequest(details)] = failures.as_slice() else {
        panic!("expected one bad request");
    };
    assert!(!format!("{failure:?}").contains(secret));
    assert!(!details.message.contains(secret));
    assert!(details.message.contains("echo REDACTED"));
    assert_eq!(details.body_type.as_deref(), Some("REDACTED"));
    assert_eq!(details.body_param.as_deref(), Some("REDACTED"));
    assert_eq!(details.body_code.as_deref(), Some("REDACTED"));
}

#[tokio::test]
async fn chat_timeout_notifies_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (app, state, _logging) =
        hooked_app("openai/gpt-4o-mini", address, "      timeout: 0.1\n").await;
    let hook = install(&state, Script::Listen);
    let reply = timeout(Duration::from_secs(5), app.oneshot(posted(PATH, ASK)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status(), Status::REQUEST_TIMEOUT);
    drain_tasks(&state).await;
    let failures = hook.failures.lock().unwrap();
    let [error @ ErrorClass::Timeout(_)] = failures.as_slice() else {
        panic!("expected one timeout, got {failures:?}");
    };
    assert_eq!(error.metadata().status_code, 408);
}

#[rstest]
#[case::removed(true)]
#[case::installed(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_cache_hook_reload(#[case] warm_with_hooks: bool) {
    let test = fixture(Status::OK, false).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    assert!(
        test.state
            .shared
            .cache_reinit
            .init_cache_usage(&params)
            .unwrap()
            .is_none()
    );
    if warm_with_hooks {
        install(&test.state, Script::Listen);
    }
    let body = ASK.replacen('{', r#"{"caching":true,"stream":false,"#, 1);
    let first = test.read(PATH, &body, Status::OK).await;
    assert!(first.contains(r#""model":"routed""#), "{first}");
    test.state.shared.cache_writes.wait_idle().await;
    if warm_with_hooks {
        test.state.sdk_callbacks.replace("scripted", None).unwrap();
    } else {
        install(&test.state, Script::Listen);
    }
    let cached = test.read(PATH, &body, Status::OK).await;
    assert!(cached.contains(r#""model":"routed""#), "{cached}");
    let raw = body.replacen(
        '{',
        r#"{"metadata":{"_complexity_router_return_raw_model_name":true},"#,
        1,
    );
    let original = test.post(PATH, &raw, Status::OK).await;
    assert!(original.contains(r#""model":"gpt-4o-mini""#), "{original}");
    assert_eq!(test.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn messages_system_cache_followup() {
    let test = fixture(Status::OK, false).await;
    let hook = probe(&test.state, Mode::Messages);
    let ask = format!(
        r#"{{"model":"anthropic/claude-sonnet-4-20250514","api_base":"http://{}","api_key":"sk-test","messages":[{{"role":"user","content":"start"}}],"max_tokens":12,"system":"keep this","cache_control_injection_points":[{{"location":"message","role":"system","index":null,"control":{{"type":"ephemeral"}}}}]}}"#,
        test.address
    );
    let port = messages_dispatch(&test.state);
    let steps = Direct::Native(&port, None);
    let result = steps
        .call(&test.state, serde_json::from_str(&ask).unwrap())
        .await;
    drain_tasks(&test.state).await;
    assert_eq!(answer_text(result), "hooked");
    assert_eq!(hook.gates.load(Ordering::SeqCst), 2);
    let observed = hook.system.get().unwrap();
    assert!(
        observed.contains("keep this") && observed.contains("cache_control"),
        "{observed}"
    );
    let sent = test.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("cache_control") && sent[1].contains("keep this"));
}
