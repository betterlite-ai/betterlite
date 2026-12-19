use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use rstest::rstest;

use super::support::{Fixture, call, caller, header, post_json, request};

#[tokio::test]
async fn the_target_headers_and_default_version_reach_the_route() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/watsonx/text/generation",
            Some(&auth),
            r#"{"model":"ibm/granite","stream":false}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("forwarded", reply.text());
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("text/generation", route.params.endpoint);
    assert_eq!("https://wx.example/text/generation", route.params.target);
    assert_eq!("POST", route.method);
    assert_eq!(Some("u1".to_owned()), route.auth_user);
    assert_eq!(Some("watsonx".to_owned()), route.params.custom_llm_provider);
    assert_eq!(Some(false), route.params.is_streaming_request);
    assert_eq!(
        Some("application/json".to_owned()),
        header(&route.params.custom_headers, "content-type")
    );
    assert_eq!(
        Some("application/json".to_owned()),
        header(&route.params.custom_headers, "accept")
    );
    assert_eq!(
        Some("Bearer wx-token".to_owned()),
        header(&route.params.custom_headers, "authorization")
    );
    let query = route.params.query_params.as_ref().expect("the query");
    assert_eq!(Some("2024-03-13"), query.get("version").map(String::as_str));
    assert_eq!(1, query.len());
}

#[tokio::test]
async fn a_caller_version_and_the_last_repeated_value_are_kept() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/watsonx/text/generation?version=&tag=first&tag=last",
            Some(&auth),
            "{}",
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    let query = calls[0].params.query_params.as_ref().expect("the query");
    assert_eq!(Some(""), query.get("version").map(String::as_str));
    assert_eq!(Some("last"), query.get("tag").map(String::as_str));
}

#[rstest]
#[case::true_bool(r#"{"stream":true}"#, true)]
#[case::false_bool(r#"{"stream":false}"#, false)]
#[case::non_empty_text(r#"{"stream":"false"}"#, true)]
#[case::zero(r#"{"stream":0}"#, false)]
#[case::empty_text(r#"{"stream":""}"#, false)]
#[case::missing("{}", false)]
#[tokio::test]
async fn the_stream_flag_is_the_bodys_truthiness(#[case] body: &str, #[case] expected: bool) {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), body),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(expected), calls[0].params.is_streaming_request);
}

#[tokio::test]
async fn a_multipart_stream_text_is_truthy() {
    let boundary = "X-BOUNDARY";
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"stream\"\r\n\r\nfalse\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let incoming = request(
        "POST",
        "/watsonx/text/generation",
        Some(&auth),
        &[("content-type", content_type.as_str())],
        Body::from(body),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(true), calls[0].params.is_streaming_request);
}

#[tokio::test]
async fn a_multipart_stream_list_part_is_truthy() {
    let boundary = "X-BOUNDARY";
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"stream[]\"\r\n\r\nfalse\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let incoming = request(
        "POST",
        "/watsonx/text/generation",
        Some(&auth),
        &[("content-type", content_type.as_str())],
        Body::from(body),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(true), calls[0].params.is_streaming_request);
}

#[tokio::test]
async fn a_multipart_stream_file_part_is_truthy() {
    let boundary = "X-BOUNDARY";
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"stream\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nuploaded\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let incoming = request(
        "POST",
        "/watsonx/text/generation",
        Some(&auth),
        &[("content-type", content_type.as_str())],
        Body::from(body),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(true), calls[0].params.is_streaming_request);
}

#[rstest]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn every_declared_method_reaches_the_watsonx_route(#[case] method: &str) {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        method,
        "/watsonx/text/generation",
        Some(&auth),
        &[],
        Body::empty(),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(1, calls.len());
    assert_eq!(method, calls[0].method);
    assert_eq!("text/generation", calls[0].params.endpoint);
}

#[tokio::test]
async fn the_bare_trailing_slash_reaches_the_watsonx_route_with_an_empty_endpoint() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request("GET", "/watsonx/", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(1, calls.len());
    assert_eq!("", calls[0].params.endpoint);
}

#[tokio::test]
async fn a_get_request_is_not_streaming_and_is_not_read() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        "GET",
        "/watsonx/text/generation",
        Some(&auth),
        &[("content-type", "application/json")],
        Body::from(r#"{"stream":true}"#),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(false), calls[0].params.is_streaming_request);
}

#[tokio::test]
async fn a_json_body_that_is_not_an_object_is_not_streaming() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), "[1,2]"),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(Some(false), calls[0].params.is_streaming_request);
}

#[tokio::test]
async fn an_invalid_json_body_answers_400() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), "{bad"),
    )
    .await;
    assert_eq!(StatusCode::BAD_REQUEST, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("the request body is not valid JSON"),
        parsed
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
}

#[tokio::test]
async fn a_missing_base_answers_500_before_the_body_is_read() {
    let (deps, handles) = Fixture::new().without("WATSONX_API_BASE").build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), "{bad"),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    let parsed: JsonValue = reply.json();
    let message = parsed
        .get("detail")
        .and_then(|detail| detail.get("error"))
        .and_then(JsonValue::as_str);
    assert!(message.is_some_and(|text| text.contains("Watsonx URL not set")));
    assert!(handles.routes.take_calls().is_empty());
}

#[tokio::test]
async fn missing_credentials_answer_500_before_the_body_is_read() {
    let (deps, handles) = Fixture::new().without("WATSONX_TOKEN").build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), "{bad"),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("API key is required"),
        parsed
            .get("detail")
            .and_then(|detail| detail.get("error"))
            .and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
}

#[tokio::test]
async fn a_route_failure_answers_its_denial_with_its_headers() {
    let (deps, handles) = Fixture::new().build();
    handles.routes.failing(ProxyException {
        message: "route broke".to_owned(),
        error_type: "server_error".to_owned(),
        param: None,
        code: "500".to_owned(),
        openai_code: Some("500".to_owned()),
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "call-wx".to_owned())]),
        provider_specific_fields: BTreeMap::new(),
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/watsonx/text/generation", Some(&auth), "{}"),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    assert_eq!(
        Some("call-wx".to_owned()),
        reply.header("x-litellm-call-id")
    );
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("route broke"),
        parsed
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
    );
}
