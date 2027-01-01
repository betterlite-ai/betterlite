use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use serde_json::Number;

use super::handler_hooks::{CALL_ID, PROVIDER_FAILURE, Route, SPEECH, TRANSCRIPTION, request};
use crate::app::inference::attempt_logging::own_call::tests::{OwnLog, record_own};
use crate::routes::chat::call_hooks::tests::{Exchanged, drain_tasks, exchanged, hooked_app};

// the booted deployment named routed gets an id, the master key authenticates, and a failed attempt is not retried
const EXTRA: &str = "    model_info: {id: routed-one}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings: {num_retries: 0}\n";

// the exchange, the key hash the preparation wrote for the pre-call hook, and what the call's own state logged
async fn logged_call(
    route: Route,
    status: &str,
    body: &str,
) -> (Exchanged, Option<String>, Arc<OwnLog>) {
    let answer = reply(status, &[("content-type", route.content_type)], body);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(route.model, upstream.address, EXTRA).await;
    let logged = record_own(&state);
    let exchange = exchanged(app, request(route), upstream).await;
    drain_tasks(&state).await;
    let seen = test.hooks.pre_call_data();
    let hash = seen[0]
        .as_ref()
        .and_then(|data| data.get("metadata"))
        .and_then(|metadata| metadata.get("user_api_key_hash"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    assert!(hash.is_some());
    (exchange, hash, logged)
}

#[tokio::test]
async fn own_log_a_routed_speech_logs_once_with_its_binary_summary() {
    let (exchange, hash, logged) = logged_call(SPEECH, "200 OK", SPEECH.answer).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    let event = &successes[0];
    assert_eq!(event.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.call_type, "aspeech");
    assert_eq!(event.model_id.as_deref(), Some("routed-one"));
    assert_eq!(event.key_hash, hash);
    let Some(Json::Object(summary)) = &event.response else {
        panic!("the speech logged no summary: {:?}", event.response);
    };
    let text = |value: &str| Json::Text(value.to_owned());
    assert_eq!(summary.get("object"), Some(&text("binary")));
    assert_eq!(summary.get("content_type"), Some(&text("audio/mpeg")));
    let length = Number::from(SPEECH.answer.len());
    assert_eq!(summary.get("num_bytes"), Some(&Json::Number(length)));
    assert!(logged.failures().is_empty());
}

#[tokio::test]
async fn own_log_a_routed_transcription_logs_once_with_the_call_id_deployment_and_key_hash() {
    let (exchange, hash, logged) = logged_call(TRANSCRIPTION, "200 OK", TRANSCRIPTION.answer).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].call_type, "atranscription");
    assert_eq!(successes[0].model_id.as_deref(), Some("routed-one"));
    assert_eq!(successes[0].key_hash, hash);
    assert!(logged.failures().is_empty());
}

#[tokio::test]
async fn own_log_a_failed_transcription_logs_one_failure_and_no_success() {
    let failed = "500 Internal Server Error";
    let (exchange, hash, logged) = logged_call(TRANSCRIPTION, failed, PROVIDER_FAILURE).await;
    assert!(exchange.status.is_server_error(), "{}", exchange.body);
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(failures[0].model_id.as_deref(), Some("routed-one"));
    assert_eq!(failures[0].key_hash, hash);
    assert!(logged.successes().is_empty());
}
