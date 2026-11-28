use std::time::Duration;

use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::api::realtime_session_relay::error::RealtimeSessionRelayError;
use crate::api::realtime_session_state::TRANSCRIPTION_COMPLETED;
use crate::api::realtime_session_state::logging::SUCCESS_LOGGED_KEY;

use super::harness::Push;
use super::harness::SESSION_CREATED;
use super::harness::ScriptedProviderConfig;
use super::harness::harness;
use super::harness::message_types;
use super::harness::run;

// A session that never ends fails its own test instead of waiting for the runner's timeout
const SESSION_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn frames_flow_both_ways_in_one_session() {
    let (mut fixture, source) = harness();
    fixture.client.data().queue("hello");
    fixture.backend_reactions = vec![vec![Push::Frame(String::from(SESSION_CREATED))]];
    fixture.client_reactions = vec![vec![Push::Close(1000, String::from("done"))]];
    let client = fixture.client.clone();
    let backend = fixture.backend.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("the session relay finishes");
    assert_eq!(backend.sent(), vec![String::from("hello")]);
    assert_eq!(client.sent(), vec![String::from(SESSION_CREATED)]);
    assert_eq!(client.closes(), vec![(1000, Some(String::from("done")))],);
    assert_eq!(client.receives(), 1);
}

#[tokio::test]
async fn a_backend_frame_reaches_the_client_while_it_sends_nothing() {
    let (fixture, source) = harness();
    fixture.sender.text(SESSION_CREATED).await;
    fixture.sender.close_with(1000, "done").await;
    let client = fixture.client.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("the session relay finishes");
    assert_eq!(client.sent(), vec![String::from(SESSION_CREATED)]);
    assert_eq!(client.closes(), vec![(1000, Some(String::from("done")))],);
    assert_eq!(client.receives(), 0);
}

#[tokio::test]
async fn a_client_disconnect_flushes_usage_logs_and_leaves_the_client_open() {
    let (mut fixture, source) = harness();
    fixture.log_success = true;
    fixture.provider = Some(ScriptedProviderConfig {
        unbilled_seconds: Some(2),
    });
    fixture.client.data().queue_failure("the client went away");
    let client = fixture.client.clone();
    let logging = fixture.logging.clone();
    let token = CancellationToken::new();
    let (result, state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("a disconnect ends the session cleanly");
    assert!(client.closes().is_empty());
    assert_eq!(client.receives(), 1);
    assert_eq!(logging.dispatch_count(), 1);
    assert!(
        logging
            .detail_keys()
            .contains(&String::from(SUCCESS_LOGGED_KEY))
    );
    assert_eq!(
        message_types(&state.messages),
        vec![String::from(TRANSCRIPTION_COMPLETED)],
    );
    assert!(state.messages[0].get("usage").is_some());
    assert!(state.client.is_some());
}

#[tokio::test]
async fn a_backend_close_1000_closes_the_client_with_it() {
    let (fixture, source) = harness();
    fixture.sender.close_with(1000, "bye").await;
    let client = fixture.client.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("a clean close ends the session");
    assert!(client.sent().is_empty());
    assert_eq!(client.closes(), vec![(1000, Some(String::from("bye")))]);
}

#[tokio::test]
async fn a_backend_send_failure_stops_client_reads_then_drains_and_closes() {
    let (mut fixture, source) = harness();
    fixture.client.data().queue("first");
    fixture.client.data().queue("second");
    fixture.backend.data().fail_send(0);
    fixture.backend_reactions = vec![vec![
        Push::Frame(String::from(SESSION_CREATED)),
        Push::Close(1001, String::from("upstream gone")),
    ]];
    let client = fixture.client.clone();
    let backend = fixture.backend.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("the drained close ends the session");
    assert!(backend.sent().is_empty());
    assert_eq!(client.receives(), 1);
    assert_eq!(client.incoming(), 1);
    assert_eq!(
        client.closes(),
        vec![(1001, Some(String::from("upstream gone")))],
    );
    let texts = client.sent();
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0], SESSION_CREATED);
}

#[tokio::test]
async fn the_cancellation_token_ends_the_session_like_a_disconnect() {
    let (mut fixture, source) = harness();
    fixture.log_success = true;
    fixture.provider = Some(ScriptedProviderConfig {
        unbilled_seconds: Some(1),
    });
    let client = fixture.client.clone();
    let logging = fixture.logging.clone();
    let token = CancellationToken::new();
    token.cancel();
    let (result, state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the session relay ended");
    result.expect("cancellation ends the session cleanly");
    assert!(client.closes().is_empty());
    assert_eq!(client.receives(), 0);
    assert_eq!(logging.dispatch_count(), 1);
    assert_eq!(
        message_types(&state.messages),
        vec![String::from(TRANSCRIPTION_COMPLETED)],
    );
}

#[tokio::test]
async fn a_missing_source_is_a_no_source_error() {
    let (fixture, _source) = harness();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, None, &token))
        .await
        .expect("the session relay ended");
    assert!(matches!(result, Err(RealtimeSessionRelayError::NoSource)));
}

#[tokio::test]
async fn a_backend_step_failure_closes_the_client_with_the_proxy_error() {
    let (mut fixture, source) = harness();
    fixture.client.data().fail_send(0);
    fixture.sender.text(SESSION_CREATED).await;
    let client = fixture.client.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the failed step ends the session");
    result.expect("a failed backend step still closes the client");
    assert_eq!(
        client.closes(),
        vec![(
            1011,
            Some(String::from(
                "proxy failed while relaying the upstream websocket"
            ))
        )],
    );
}

#[tokio::test]
async fn a_client_frame_the_buffer_refuses_ends_the_session_as_a_disconnect() {
    let (mut fixture, source) = harness();
    fixture.provider = Some(ScriptedProviderConfig {
        unbilled_seconds: None,
    });
    fixture.log_success = true;
    fixture.client.data().queue("[1, 2]");
    let client = fixture.client.clone();
    let logging = fixture.logging.clone();
    let token = CancellationToken::new();
    let (result, _state) = timeout(SESSION_TIMEOUT, run(fixture, Some(source), &token))
        .await
        .expect("the refused client frame ends the session");
    result.expect("a disconnect ends the session cleanly");
    assert!(client.closes().is_empty());
    assert_eq!(client.receives(), 1);
    assert_eq!(logging.dispatch_count(), 1);
}
