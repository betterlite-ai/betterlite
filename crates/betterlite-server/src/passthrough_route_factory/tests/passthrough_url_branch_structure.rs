use axum::http::Method;
use axum::http::StatusCode;

use super::support;

#[tokio::test]
async fn a_url_call_runs_the_relay_inside_the_sse_opener() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let state = scripted.state();
    assert_eq!(state.pings.len(), 1);
    assert!(state.pings[0].is_none());
    assert_eq!(state.relayed.len(), 1);
}

#[tokio::test]
async fn the_relay_result_becomes_the_response() {
    let scripted = support::scripted();
    scripted.state().reply = Some(support::bytes_reply(201, &[("x-upstream", "yes")], "hello"));
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(support::header_text(&response, "x-upstream"), "yes");
    assert_eq!(support::body_text(response).await, "hello");
}

#[tokio::test]
async fn a_streamed_reply_becomes_a_streaming_response() {
    let scripted = support::scripted();
    scripted.state().reply = Some(support::stream_reply(&["first", "second"]));
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(support::body_text(response).await, "firstsecond");
}

#[tokio::test]
async fn the_relay_error_is_returned() {
    let scripted = support::scripted();
    scripted.state().relay_failure = Some(support::proxy_error(
        "502",
        "upstream_error",
        "the upstream failed",
    ));
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request("{}");
    let error = support::call_default(&endpoint, &mut request)
        .await
        .unwrap_err();
    assert_eq!(error.message, "the upstream failed");
    assert_eq!(error.code, "502");
}

#[tokio::test]
async fn the_incoming_request_carries_the_method_headers_query_and_body() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request_with(
        "POST",
        "/custom?from=url",
        &[("x-extra", "1")],
        r#"{"a": 1}"#,
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let incoming = support::first_incoming(&scripted);
    assert_eq!(incoming.method, Method::POST);
    assert_eq!(
        incoming
            .headers
            .get("x-extra")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        incoming.query_params.get("from").map(String::as_str),
        Some("url")
    );
    assert_eq!(incoming.body.bytes.as_ref(), br#"{"a": 1}"#.as_slice());
    assert!(incoming.body.form.is_none());
    assert!(incoming.signed_raw_body.is_none());
}

#[tokio::test]
async fn the_incoming_request_carries_the_decoded_multipart_form() {
    let scripted = support::scripted();
    let endpoint = support::url_endpoint(&scripted, support::params(support::TARGET));
    let mut request = support::request_of(
        "POST",
        "/custom",
        "multipart/form-data; boundary=b",
        "--b\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nvalue\r\n--b--\r\n",
    );
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let incoming = support::first_incoming(&scripted);
    let form = incoming.body.form.as_ref().unwrap();
    assert_eq!(form.items.len(), 1);
    assert_eq!(form.items[0].name, "field");
}
