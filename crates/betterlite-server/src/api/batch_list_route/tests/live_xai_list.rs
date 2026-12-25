use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use axum::routing::any;
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;

use super::super::BatchListRouteState;
use super::super::transport::ProviderError;
use super::{managed_config, start_upstream, xai_listing};
use crate::routes::tests::state_for;

const EMPTY_LIST: &str = r#"{"batches":[],"pagination_token":null}"#;

// an xAI batch upstream that records the authorization header of every listing it answers
fn recording_upstream(seen: &Arc<Mutex<Vec<String>>>) -> Router {
    let capture = Arc::clone(seen);
    Router::new().route(
        "/v1/batches",
        any(move |request: Request<Body>| {
            let headers_seen = Arc::clone(&capture);
            async move {
                let authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                headers_seen
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(authorization);
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/json")],
                    EMPTY_LIST,
                )
            }
        }),
    )
}

// a manager that answers the given names, installed as the route state's live reader
fn reader_state(answers: &[(&str, &str)]) -> (BatchListRouteState, Arc<RecordingReader>) {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, answers);
    let mut route_state = BatchListRouteState::new(&state_for(&managed_config()));
    route_state.secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    (route_state, reader)
}

fn answer(reader: &RecordingReader, answers: &[(&str, &str)]) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            answers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
}

fn asked(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn sent(seen: &Mutex<Vec<String>>) -> Vec<String> {
    seen.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

// the model-targeted route hands a deployment's empty base and key over as Some(""), which LiteLLM's `or` chains skip like absent ones
#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn live_xai_list_reads_the_base_and_key_per_request(#[case] passed: Option<&str>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (address, mut upstream_tasks) = start_upstream(recording_upstream(&seen)).await;
    let base = format!("http://{address}");
    let (route_state, reader) = reader_state(&[
        ("XAI_API_BASE", base.as_str()),
        ("XAI_API_KEY", "vault-xai-one"),
    ]);

    let first = xai_listing(
        &route_state,
        passed.map(str::to_owned),
        passed.map(SecretString::from),
    )
    .await;
    answer(&reader, &[("XAI_API_KEY", "vault-xai-two")]);
    let second = xai_listing(
        &route_state,
        passed.map(str::to_owned),
        passed.map(SecretString::from),
    )
    .await;

    first.expect("the first listing reaches the reader's base");
    second.expect("the second listing reaches the reader's base");
    assert_eq!(
        sent(&seen),
        ["Bearer vault-xai-one", "Bearer vault-xai-two"]
    );
    assert_eq!(
        asked(&reader),
        ["XAI_API_BASE", "XAI_API_KEY", "XAI_API_BASE", "XAI_API_KEY"]
    );
    upstream_tasks.abort_all();
}

#[tokio::test]
async fn live_xai_list_asks_nothing_when_the_call_names_its_base_and_key() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (address, mut upstream_tasks) = start_upstream(recording_upstream(&seen)).await;
    let (route_state, reader) = reader_state(&[
        ("XAI_API_BASE", "http://127.0.0.1:9"),
        ("XAI_API_KEY", "vault-xai-key"),
    ]);
    let key = Some(SecretString::from("call-key"));

    xai_listing(&route_state, Some(format!("http://{address}")), key)
        .await
        .expect("the listing reaches the call's base");

    assert_eq!(sent(&seen), ["Bearer call-key"]);
    assert!(asked(&reader).is_empty());
    upstream_tasks.abort_all();
}

#[tokio::test]
async fn live_xai_list_keeps_the_loaded_xai_key_over_the_variable() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (address, mut upstream_tasks) = start_upstream(recording_upstream(&seen)).await;
    let (mut route_state, reader) = reader_state(&[("XAI_API_KEY", "vault-xai-key")]);
    route_state.xai_settings.xai_key = Some(SecretString::from("module-key"));

    xai_listing(&route_state, Some(format!("http://{address}")), None)
        .await
        .expect("the listing reaches the call's base");

    assert_eq!(sent(&seen), ["Bearer module-key"]);
    assert!(asked(&reader).is_empty());
    upstream_tasks.abort_all();
}

#[tokio::test]
async fn live_xai_list_without_any_key_answers_a_missing_key_error() {
    let (route_state, reader) = reader_state(&[]);

    let outcome = xai_listing(&route_state, Some(String::from("http://127.0.0.1:9")), None).await;

    assert!(matches!(
        outcome,
        Err(ProviderError::Xai(XaiBatchesError::MissingApiKey))
    ));
    assert_eq!(asked(&reader), ["XAI_API_KEY"]);
}
