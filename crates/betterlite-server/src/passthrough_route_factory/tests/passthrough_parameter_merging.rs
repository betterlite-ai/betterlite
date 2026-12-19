use indexmap::IndexMap;

use super::super::state::{PassThroughState, set_passthrough_state};
use super::support;

#[tokio::test]
async fn the_parsed_query_params_are_merged_under_the_route_params() {
    let scripted = support::scripted();
    let mut params = support::params(support::TARGET);
    params.query_params = Some(support::plain_query(&[("shared", "route"), ("route", "r")]));
    let endpoint = support::url_endpoint(&scripted, params);
    let mut request = support::request_with(
        "POST",
        "/custom?from=url&shared=url",
        &[],
        r#"{"query_params": {"body": "b", "shared": "body"}}"#,
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let args = support::first_relay_args(&scripted);
    // a JSON body supplies only its query_params field; the URL query stays on the incoming request
    let expected = IndexMap::from([
        ("body".to_owned(), "b".to_owned()),
        ("shared".to_owned(), "route".to_owned()),
        ("route".to_owned(), "r".to_owned()),
    ]);
    assert_eq!(args.query_params, Some(expected));
    let incoming = support::first_incoming(&scripted);
    assert_eq!(
        incoming.query_params.get("shared").map(String::as_str),
        Some("url")
    );
}

#[tokio::test]
async fn a_plain_json_body_adds_no_query_params() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).query_params,
        Some(IndexMap::new())
    );
}

#[tokio::test]
async fn a_plain_json_body_is_not_a_custom_body() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert!(support::first_relay_args(&scripted).custom_body.is_none());
}

#[tokio::test]
async fn the_parsed_custom_body_reaches_the_relay() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"custom_body": {"a": 1}}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).custom_body,
        Some(support::json_map(r#"{"a": 1}"#))
    );
}

#[tokio::test]
async fn the_state_custom_body_wins_over_the_parsed_one() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"custom_body": {"parsed": true}}"#);
    set_passthrough_state(
        request.extensions_mut(),
        PassThroughState {
            custom_body: Some(support::json_map(r#"{"state": true}"#)),
            raw_body: None,
            deployment_model_info: None,
        },
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::first_relay_args(&scripted).custom_body,
        Some(support::json_map(r#"{"state": true}"#))
    );
}

#[tokio::test]
async fn a_multipart_body_supplies_the_whole_body_unless_a_custom_body_is_given() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut whole = support::request_of(
        "POST",
        "/custom",
        "multipart/form-data; boundary=x",
        r#"{"part": "value"}"#,
    );
    support::call_default(&endpoint, &mut whole).await.unwrap();
    let mut explicit = support::request_of(
        "POST",
        "/custom",
        "multipart/form-data; boundary=x",
        r#"{"custom_body": {"explicit": true}}"#,
    );
    support::call_default(&endpoint, &mut explicit)
        .await
        .unwrap();
    let state = scripted.state();
    assert_eq!(
        state.relayed[0].0.custom_body,
        Some(support::json_map(r#"{"part": "value"}"#))
    );
    assert_eq!(
        state.relayed[1].0.custom_body,
        Some(support::json_map(r#"{"explicit": true}"#))
    );
}

#[tokio::test]
async fn a_json_body_with_stream_marks_the_request_streaming() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"stream": true}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(support::first_relay_args(&scripted).stream, Some(true));
}

#[tokio::test]
async fn a_query_param_that_is_not_a_string_is_refused() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"query_params": {"a": 1}}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "query_params.a must be a string");
    assert_eq!(error.code, "400");
    assert!(scripted.state().relayed.is_empty());
}

#[tokio::test]
async fn a_custom_body_that_is_not_an_object_is_refused() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"custom_body": []}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "custom_body must be an object");
}

#[tokio::test]
async fn a_stream_that_is_not_a_boolean_is_refused() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request(r#"{"stream": "yes"}"#);
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "stream must be a boolean");
}

#[tokio::test]
async fn a_json_body_that_is_not_an_object_is_refused() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("[1]");
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "the request body must be a JSON object");
}
