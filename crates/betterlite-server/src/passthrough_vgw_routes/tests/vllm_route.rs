use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;

use super::support::{
    Fixture, call, caller, chunks, header, metadata_value, post_json, request, upstream,
};
use crate::passthrough_route_helpers::router_relay::{
    RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};

#[tokio::test]
async fn a_router_model_streams_the_router_reply() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    let router = handles.router.as_ref().expect("a configured router");
    router.replying(Ok(RouterPassthroughReply::StatusStream {
        status: 201,
        headers: vec![
            ("x-upstream".to_owned(), "yes".to_owned()),
            ("transfer-encoding".to_owned(), "chunked".to_owned()),
            ("server".to_owned(), "upstream".to_owned()),
        ],
        stream: chunks(vec![Ok(b"he".to_vec()), Ok(b"llo".to_vec())]),
    }));
    let auth = caller(r#"{"user_id":"u1","team_id":"t1"}"#);
    let incoming = request(
        "POST",
        "/vllm/chat/completions?beta=1&beta=2",
        Some(&auth),
        &[("content-type", "application/json"), ("x-trace", "t-1")],
        Body::from(r#"{"model":"router-model","stream":true,"messages":[]}"#),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::CREATED, reply.status);
    assert_eq!("hello", reply.text());
    assert_eq!(Some("yes".to_owned()), reply.header("x-upstream"));
    assert_eq!(None, reply.header("transfer-encoding"));
    assert_eq!(None, reply.header("server"));
    let calls = router.take_calls();
    assert_eq!(1, calls.len());
    assert_router_call(&calls[0]);
}

fn assert_router_call(sent: &RouterPassthroughCall) {
    assert_eq!("router-model", sent.model);
    assert_eq!("POST", sent.method);
    assert_eq!("chat/completions", sent.endpoint);
    assert_eq!(
        Some("2"),
        sent.request_query_params.get("beta").map(String::as_str)
    );
    assert_eq!(
        Some("application/json"),
        sent.request_headers.get("content-type").map(String::as_str)
    );
    assert_eq!(
        Some("t-1"),
        sent.request_headers.get("x-trace").map(String::as_str)
    );
    let body = sent.json.as_ref().expect("the JSON body travels as json");
    assert_eq!(
        Some("router-model"),
        body.get("model").and_then(JsonValue::as_str)
    );
    assert_eq!(Some(true), body.get("stream").and_then(JsonValue::as_bool));
    assert!(sent.stream);
    assert_eq!(
        JsonValue::String("u1".to_owned()),
        metadata_value(&sent.litellm_metadata, "user_api_key_user_id")
    );
}

#[tokio::test]
async fn every_declared_method_reaches_the_route() {
    let auth = caller(r#"{"user_id":"u1"}"#);
    let put = call(
        Fixture::new().build().0,
        request(
            "PUT",
            "/vllm/chat/completions",
            Some(&auth),
            &[],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, put.status);
    let delete = call(
        Fixture::new().build().0,
        request(
            "DELETE",
            "/vllm/chat/completions",
            Some(&auth),
            &[],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, delete.status);
    let patch = call(
        Fixture::new().build().0,
        request(
            "PATCH",
            "/vllm/chat/completions",
            Some(&auth),
            &[],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, patch.status);
}

#[tokio::test]
async fn a_buffered_router_reply_is_relayed() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    let router = handles.router.as_ref().expect("a configured router");
    router.replying(Ok(RouterPassthroughReply::Buffered(upstream(
        201,
        &[("x-routed", "1")],
        "routed",
    ))));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"router-model"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::CREATED, reply.status);
    assert_eq!("routed", reply.text());
    assert_eq!(Some("1".to_owned()), reply.header("x-routed"));
    assert_eq!(1, router.take_calls().len());
}

#[tokio::test]
async fn a_form_request_sends_no_json_and_is_not_streaming() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    let router = handles.router.as_ref().expect("a configured router");
    router.replying(Ok(RouterPassthroughReply::Buffered(upstream(
        200,
        &[("x-up", "1"), ("server", "up")],
        "buffered",
    ))));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        "POST",
        "/vllm/chat/completions",
        Some(&auth),
        &[("content-type", "application/x-www-form-urlencoded")],
        Body::from("model=router-model&stream=true"),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("buffered", reply.text());
    assert_eq!(Some("1".to_owned()), reply.header("x-up"));
    assert_eq!(None, reply.header("server"));
    let calls = router.take_calls();
    let sent = &calls[0];
    assert!(sent.json.is_none());
    assert!(!sent.stream);
    assert_eq!(
        Some("application/x-www-form-urlencoded"),
        sent.request_headers.get("content-type").map(String::as_str)
    );
}

#[tokio::test]
async fn a_json_content_type_with_parameters_sends_the_body_as_json() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    let router = handles.router.as_ref().expect("a configured router");
    router.replying(Ok(RouterPassthroughReply::Buffered(upstream(
        200,
        &[],
        "ok",
    ))));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        "POST",
        "/vllm/chat/completions",
        Some(&auth),
        &[("content-type", "application/json; charset=utf-8")],
        Body::from(r#"{"model":"router-model"}"#),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    assert!(router.take_calls()[0].json.is_some());
}

#[tokio::test]
async fn a_byte_stream_reply_answers_500() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    handles
        .router
        .as_ref()
        .expect("a configured router")
        .replying(Ok(RouterPassthroughReply::ByteStream(chunks(vec![Ok(
            b"x".to_vec(),
        )]))));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"router-model"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
}

#[tokio::test]
async fn a_router_upstream_status_is_relayed() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    handles
        .router
        .as_ref()
        .expect("a configured router")
        .replying(Err(RouterPassthroughError::UpstreamStatus(upstream(
            429,
            &[("retry-after", "1")],
            "slow down",
        ))));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"router-model"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::TOO_MANY_REQUESTS, reply.status);
    assert_eq!("slow down", reply.text());
    assert_eq!(Some("1".to_owned()), reply.header("retry-after"));
}

#[tokio::test]
async fn another_router_error_answers_500() {
    let (deps, handles) = Fixture::new().models(&["router-model"]).build();
    handles
        .router
        .as_ref()
        .expect("a configured router")
        .replying(Err(RouterPassthroughError::Other("boom".to_owned())));
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"router-model"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
}

#[tokio::test]
async fn a_router_model_without_a_router_takes_the_provider_factory() {
    let (deps, handles) = Fixture::new()
        .models(&["router-model"])
        .without_router()
        .build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = r#"{"model":"router-model","stream":true}"#;
    let reply = call(deps, post_json("/vllm/chat/completions", Some(&auth), body)).await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("forwarded", reply.text());
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("chat/completions", route.params.endpoint);
    assert_eq!("https://vllm.example/chat/completions", route.params.target);
    assert_eq!(None, route.params.custom_llm_provider);
    assert_eq!(Some(true), route.params.is_streaming_request);
    assert_eq!(None, route.params.query_params);
    assert_eq!(
        Some("sk-vllm".to_owned()),
        header(&route.params.custom_headers, "x-api-key")
    );
    assert_eq!("POST", route.method);
    assert_eq!(Some("u1".to_owned()), route.auth_user);
    assert_eq!(body, route.body);
}

#[tokio::test]
async fn a_body_without_a_router_model_takes_the_provider_factory() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"other"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!(1, handles.routes.take_calls().len());
    assert!(
        handles
            .router
            .as_ref()
            .expect("a configured router")
            .take_calls()
            .is_empty()
    );
}

#[tokio::test]
async fn a_factory_failure_answers_its_denial_with_its_headers() {
    let (deps, handles) = Fixture::new().build();
    handles.routes.failing(ProxyException {
        message: "factory broke".to_owned(),
        error_type: "server_error".to_owned(),
        param: None,
        code: "500".to_owned(),
        openai_code: Some("500".to_owned()),
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "call-vllm".to_owned())]),
        provider_specific_fields: BTreeMap::new(),
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/vllm/chat/completions",
            Some(&auth),
            r#"{"model":"other"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    assert_eq!(
        Some("call-vllm".to_owned()),
        reply.header("x-litellm-call-id")
    );
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("factory broke"),
        parsed
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
    );
}

#[tokio::test]
async fn a_get_request_reads_no_body_and_takes_the_factory() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request("GET", "/vllm/models", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("models", route.params.endpoint);
    assert_eq!("https://vllm.example/models", route.params.target);
    assert_eq!(Some(false), route.params.is_streaming_request);
    assert_eq!("GET", route.method);
    assert_eq!("", route.body);
}

#[tokio::test]
async fn the_bare_trailing_slash_reaches_the_route_with_an_empty_endpoint() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request("GET", "/vllm/", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!("", calls[0].params.endpoint);
    assert_eq!("https://vllm.example/", calls[0].params.target);
}

#[tokio::test]
async fn an_invalid_json_body_answers_400() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/vllm/chat/completions", Some(&auth), "{bad"),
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
async fn a_json_body_that_is_not_an_object_answers_400() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json("/vllm/chat/completions", Some(&auth), "[1,2]"),
    )
    .await;
    assert_eq!(StatusCode::BAD_REQUEST, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("the request body must be a JSON object"),
        parsed
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
}

#[tokio::test]
async fn an_unsupported_content_type_answers_400() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        "POST",
        "/vllm/embeddings",
        Some(&auth),
        &[("content-type", "text/plain")],
        Body::from("hello"),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::BAD_REQUEST, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("Invalid form payload: Unsupported content type: text/plain"),
        parsed.get("detail").and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
}
