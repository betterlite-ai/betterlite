use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::api::audio_file_input::AudioFile;
use betterlite_openai::api::audio_file_input::hashing::get_audio_file_content_hash;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tower::ServiceExt as _;

use super::handler_hooks::{CALL_ID, PROVIDER_FAILURE, Route, SPEECH, TRANSCRIPTION, request};
use super::support::{authenticated_request, config_with, transcription_form};
use crate::api::audio_routes::upload::NoFiles;
use crate::app::inference::attempt_logging::own_call::tests::{OwnEvent, OwnLog, record_own, said};
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::chat::call_hooks::tests::{Exchanged, drain_tasks, exchanged, hooked_app};
use crate::routes::tests::{router, state_for};

// a model no provider serves, so get_llm_provider refuses it after the object is built
const UNSERVED: &str = "mystery-audio-model";
const UNSERVED_SPEECH: &str = r#"{"model":"mystery-audio-model","input":"hello","voice":"alloy"}"#;

// the booted deployment named routed gets an id, the master key authenticates, and a failed attempt is not retried
const EXTRA: &str = "    model_info: {id: routed-one}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings: {num_retries: 0}\n";

// a speech provider with a client of its own, which reads the state's metadata instead of the openai SDK's
const ELEVENLABS: Route = Route {
    model: "elevenlabs/eleven_multilingual_v2",
    ..SPEECH
};

// a native transcription provider, whose client logs on the state the call lends it
const DEEPGRAM: Route = Route {
    model: "deepgram/nova-2",
    answer: r#"{"metadata":{"duration":1},"results":{"channels":[{"alternatives":[{"transcript":"hello","confidence":0.9}]}]}}"#,
    ..TRANSCRIPTION
};

// the transcript of a ten second clip, which whisper-1 prices above zero
const TIMED: &str = r#"{"text":"hello","duration":10}"#;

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

#[rstest]
#[case::openai(SPEECH)]
#[case::elevenlabs(ELEVENLABS)]
#[tokio::test]
async fn own_log_a_speech_logs_its_input_and_the_keys_metadata(#[case] route: Route) {
    let (exchange, hash, logged) = logged_call(route, "200 OK", route.answer).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(successes[0].key_hash, hash);
    assert_eq!(successes[0].messages, said("hello"));
    assert!(logged.failures().is_empty());
}

#[rstest]
#[case::openai(SPEECH)]
#[case::elevenlabs(ELEVENLABS)]
#[tokio::test]
async fn own_log_a_failed_speech_logs_the_keys_metadata(#[case] route: Route) {
    let failed = "500 Internal Server Error";
    let (exchange, hash, logged) = logged_call(route, failed, PROVIDER_FAILURE).await;
    assert!(!exchange.status.is_success(), "{}", exchange.body);
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(failures[0].call_type, "aspeech");
    assert_eq!(failures[0].key_hash, hash);
    assert!(logged.successes().is_empty());
}

#[rstest]
#[case::openai(TRANSCRIPTION)]
#[case::deepgram(DEEPGRAM)]
#[tokio::test]
async fn own_log_a_transcription_logs_the_uploads_checksum_as_its_messages(#[case] route: Route) {
    let (exchange, hash, logged) = logged_call(route, "200 OK", route.answer).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let successes = logged.successes();
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].call_type, "atranscription");
    assert_eq!(successes[0].model_id.as_deref(), Some("routed-one"));
    assert_eq!(successes[0].key_hash, hash);
    let checksum = get_audio_file_content_hash(&mut AudioFile::Bytes(b"RIFF-wav"), &NoFiles);
    assert_eq!(successes[0].messages, said(&checksum));
}

#[tokio::test(flavor = "multi_thread")]
async fn own_log_a_cached_transcription_logs_its_hit_at_no_cost() {
    let answer = reply("200 OK", &[("content-type", "application/json")], TIMED);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, state, _test) = hooked_app(TRANSCRIPTION.model, upstream.address, EXTRA).await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let router = &state.shared.router;
    let installed = router.install_from_config(&state.config, true, RouterConstruction::default());
    assert!(installed.unwrap());
    let logged = record_own(&state);
    let missed = app.clone().oneshot(request(TRANSCRIPTION)).await.unwrap();
    assert_eq!(missed.status(), StatusCode::OK);
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    let hit = app.oneshot(request(TRANSCRIPTION)).await.unwrap();
    assert_eq!(hit.status(), StatusCode::OK);
    upstream.finish().unwrap();
    drain_tasks(&state).await;
    let successes = logged.successes();
    let (hits, misses): (Vec<&OwnEvent>, Vec<&OwnEvent>) = successes
        .iter()
        .partition(|event| event.cache_hit == Some(true));
    let ([hit_event], [miss_event]) = (hits.as_slice(), misses.as_slice()) else {
        panic!(
            "expected one miss and one hit, got {} and {}",
            misses.len(),
            hits.len()
        );
    };
    assert!(miss_event.cost > Decimal::ZERO);
    assert_eq!(hit_event.cost, Decimal::ZERO);
    assert_eq!(hit_event.call_id.as_deref(), Some(CALL_ID));
    assert_eq!(hit_event.call_type, "atranscription");
}

// with no router the handler calls the SDK directly, whose @client builds the object before the provider lookup refuses the model
#[rstest]
#[case::speech("/v1/audio/speech", "aspeech")]
#[case::transcription("/v1/audio/transcriptions", "atranscription")]
#[tokio::test]
async fn own_log_a_direct_call_no_provider_serves_logs_one_failure(
    #[case] path: &str,
    #[case] call_type: &str,
) {
    let config = config_with("general_settings: {master_key: sk-test}", &[]);
    let state = state_for(&config);
    let logged = record_own(&state);
    let mut request = authenticated_request(path, Some("Bearer sk-test"));
    let body = if call_type == "aspeech" {
        UNSERVED_SPEECH.as_bytes().to_vec()
    } else {
        transcription_form(UNSERVED).1
    };
    *request.body_mut() = Body::from(body);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let response = app.oneshot(request).await.unwrap();
    assert!(!response.status().is_success(), "{}", response.status());
    let header = response.headers()["x-litellm-call-id"].to_str().unwrap();
    let id = header.to_owned();
    drain_tasks(&state).await;
    let failures = logged.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].call_id.as_deref(), Some(id.as_str()));
    assert_eq!(failures[0].call_type, call_type);
    assert!(logged.successes().is_empty());
}
