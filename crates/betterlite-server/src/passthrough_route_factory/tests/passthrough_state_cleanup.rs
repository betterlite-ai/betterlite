use axum::http::Extensions;
use bytes::Bytes;

use super::super::state::{PassThroughState, set_passthrough_state, take_passthrough_state};
use super::support;

#[tokio::test]
async fn the_relay_takes_the_state_once() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    set_passthrough_state(
        request.extensions_mut(),
        PassThroughState {
            custom_body: Some(support::json_map(r#"{"a": 1}"#)),
            raw_body: Some(Bytes::from_static(b"raw")),
            deployment_model_info: Some(support::json_map(r#"{"model_id": "m"}"#)),
        },
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert!(take_passthrough_state(request.extensions_mut()).is_none());
    let incoming = support::first_incoming(&scripted);
    assert_eq!(incoming.signed_raw_body, Some(Bytes::from_static(b"raw")));
}

#[tokio::test]
async fn the_state_is_taken_even_when_the_relay_fails() {
    let scripted = support::scripted();
    scripted.state().relay_failure = Some(support::proxy_error("502", "", "down"));
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    set_passthrough_state(
        request.extensions_mut(),
        PassThroughState {
            custom_body: None,
            raw_body: Some(Bytes::from_static(b"raw")),
            deployment_model_info: None,
        },
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert!(take_passthrough_state(request.extensions_mut()).is_none());
}

#[test]
fn a_second_take_answers_none() {
    let mut extensions = Extensions::new();
    set_passthrough_state(
        &mut extensions,
        PassThroughState {
            custom_body: None,
            raw_body: Some(Bytes::from_static(b"raw")),
            deployment_model_info: None,
        },
    );
    assert!(take_passthrough_state(&mut extensions).is_some());
    assert!(take_passthrough_state(&mut extensions).is_none());
}

#[test]
fn a_state_with_no_entries_is_not_kept() {
    let mut extensions = Extensions::new();
    set_passthrough_state(&mut extensions, PassThroughState::default());
    assert!(take_passthrough_state(&mut extensions).is_none());
}
