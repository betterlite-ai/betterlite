use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;

use super::super::VgwRouteDeps;
use super::support::{
    Fixture, Handles, RecordingProcessor, call, caller, header, post_json, request,
};

#[rstest]
#[case::missing_model("POST", "/gigachat/chat/completions", r#"{"messages":[]}"#)]
#[case::empty_model("POST", "/gigachat/chat/completions", r#"{"model":""}"#)]
#[case::non_string_model("POST", "/gigachat/chat/completions", r#"{"model":7}"#)]
#[case::null_model("POST", "/gigachat/embeddings", r#"{"model":null}"#)]
#[case::substring_path("POST", "/gigachat/v1/chat/completions", "{}")]
#[case::embeddings("POST", "/gigachat/v1/embeddings", "{}")]
#[case::no_body("GET", "/gigachat/chat/completions", "")]
#[tokio::test]
async fn a_missing_model_is_refused_on_a_completion_or_embedding_endpoint(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = if method == "GET" {
        request(method, uri, Some(&auth), &[], Body::empty())
    } else {
        post_json(uri, Some(&auth), body)
    };
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::BAD_REQUEST, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("Model is required in request body"),
        parsed
            .get("detail")
            .and_then(|detail| detail.get("error"))
            .and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
    assert!(handles.tokens.take_seen().is_empty());
}

#[tokio::test]
async fn a_model_less_non_completion_request_is_forwarded() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(deps, post_json("/gigachat/models", Some(&auth), "{}")).await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("forwarded", reply.text());
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("models", route.params.endpoint);
    assert_eq!(
        "https://gigachat.devices.sberbank.ru/api/v1/models",
        route.params.target
    );
    assert_eq!(Some(false), route.params.is_streaming_request);
    assert_eq!(None, route.params.custom_llm_provider);
    assert_eq!(
        Some("Bearer giga-token".to_owned()),
        header(&route.params.custom_headers, "authorization")
    );
    assert_eq!(1, handles.tokens.take_seen().len());
}

#[tokio::test]
async fn a_direct_model_uses_the_environment_api_base_and_the_request_stream_flag() {
    let (deps, handles) = Fixture::new()
        .gigachat_api_base("https://giga.example/api")
        .build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = r#"{"model":"GigaChat-Pro","stream":true,"messages":[]}"#;
    let reply = call(
        deps,
        post_json("/gigachat/chat/completions", Some(&auth), body),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!("forwarded", reply.text());
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("chat/completions", route.params.endpoint);
    assert_eq!(
        "https://giga.example/api/chat/completions",
        route.params.target
    );
    assert_eq!(Some(true), route.params.is_streaming_request);
    assert_eq!(None, route.params.custom_llm_provider);
    assert_eq!(
        Some("Bearer giga-token".to_owned()),
        header(&route.params.custom_headers, "authorization")
    );
    assert_eq!("POST", route.method);
    assert_eq!(Some("u1".to_owned()), route.auth_user);
    assert_eq!(body, route.body);
    let seen = handles.tokens.take_seen();
    let token_request = &seen[0];
    assert!(token_request.access_token.is_none());
    assert!(token_request.credentials.is_none());
    assert!(token_request.scope.is_none());
    assert!(token_request.auth_url.is_none());
}

#[tokio::test]
async fn a_non_streaming_body_sends_the_flag_as_false() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"GigaChat-Pro","stream":"true"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    assert_eq!(
        Some(false),
        handles.routes.take_calls()[0].params.is_streaming_request
    );
}

#[tokio::test]
async fn a_get_request_reaches_the_token_with_no_body() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request("GET", "/gigachat/models", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    let route = &calls[0];
    assert_eq!("models", route.params.endpoint);
    assert_eq!(Some(false), route.params.is_streaming_request);
    assert_eq!("GET", route.method);
    assert_eq!("", route.body);
    assert_eq!(1, handles.tokens.take_seen().len());
}

#[tokio::test]
async fn a_token_error_answers_500_with_its_message() {
    let (deps, handles) = Fixture::new().build();
    handles.tokens.failing();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"GigaChat-Pro"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    let parsed: JsonValue = reply.json();
    assert_eq!(
        Some("GigaChat credentials are not set: fill in GIGACHAT_CREDENTIALS or GIGACHAT_API_KEY"),
        parsed
            .get("detail")
            .and_then(|detail| detail.get("error"))
            .and_then(JsonValue::as_str)
    );
    assert!(handles.routes.take_calls().is_empty());
    assert_eq!(1, handles.tokens.take_seen().len());
}

#[rstest]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn every_declared_method_reaches_the_gigachat_route(#[case] method: &str) {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(method, "/gigachat/models", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(1, calls.len());
    assert_eq!(method, calls[0].method);
    assert_eq!("models", calls[0].params.endpoint);
}

#[tokio::test]
async fn the_bare_trailing_slash_reaches_the_gigachat_route_with_an_empty_endpoint() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request("GET", "/gigachat/", Some(&auth), &[], Body::empty());
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::OK, reply.status);
    let calls = handles.routes.take_calls();
    assert_eq!(1, calls.len());
    assert_eq!("", calls[0].params.endpoint);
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
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "call-giga".to_owned())]),
        provider_specific_fields: BTreeMap::new(),
    });
    let auth = caller(r#"{"user_id":"u1"}"#);
    let reply = call(
        deps,
        post_json(
            "/gigachat/chat/completions",
            Some(&auth),
            r#"{"model":"GigaChat-Pro"}"#,
        ),
    )
    .await;
    assert_eq!(StatusCode::INTERNAL_SERVER_ERROR, reply.status);
    assert_eq!(
        Some("call-giga".to_owned()),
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

#[tokio::test]
async fn an_unsupported_content_type_answers_400() {
    let (deps, handles) = Fixture::new().build();
    let auth = caller(r#"{"user_id":"u1"}"#);
    let incoming = request(
        "POST",
        "/gigachat/chat/completions",
        Some(&auth),
        &[("content-type", "text/plain")],
        Body::from("hello"),
    );
    let reply = call(deps, incoming).await;
    assert_eq!(StatusCode::BAD_REQUEST, reply.status);
    assert!(handles.routes.take_calls().is_empty());
}

fn reader(base: &str) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(String::from("GIGACHAT_API_BASE"), base.to_owned());
    reader
}

async fn forwarded_target(deps: VgwRouteDeps<RecordingProcessor>, handles: &Handles) -> String {
    let auth = caller(r#"{"user_id":"u1"}"#);
    let body = r#"{"model":"GigaChat-Pro","messages":[]}"#;
    let reply = call(
        deps,
        post_json("/gigachat/chat/completions", Some(&auth), body),
    )
    .await;
    assert_eq!(StatusCode::OK, reply.status);
    handles.routes.take_calls()[0].params.target.clone()
}

#[tokio::test]
async fn live_base_the_manager_base_is_read_on_every_request() {
    let (mut deps, handles) = Fixture::new().build();
    let recording = reader("https://vault-one.example/api");
    let environment = Arc::clone(&deps.credentials.secrets.environment);
    Arc::get_mut(&mut deps.credentials)
        .expect("the fixture holds the only router")
        .secrets = live_with_reader(Arc::clone(&recording), None, environment);

    let first = forwarded_target(deps.clone(), &handles).await;
    recording.answers.lock().unwrap().insert(
        String::from("GIGACHAT_API_BASE"),
        String::from("https://vault-two.example/api"),
    );
    let second = forwarded_target(deps, &handles).await;

    assert_eq!("https://vault-one.example/api/chat/completions", first);
    assert_eq!("https://vault-two.example/api/chat/completions", second);
}

#[tokio::test]
async fn live_base_a_name_outside_hosted_keys_reads_the_map() {
    let (mut deps, handles) = Fixture::new()
        .gigachat_api_base("https://map.example/api")
        .build();
    let recording = reader("https://vault.example/api");
    let environment = Arc::clone(&deps.credentials.secrets.environment);
    let hosted_keys = Some(vec![String::from("GIGACHAT_ACCESS_TOKEN")]);
    Arc::get_mut(&mut deps.credentials)
        .expect("the fixture holds the only router")
        .secrets = live_with_reader(Arc::clone(&recording), hosted_keys, environment);

    let target = forwarded_target(deps, &handles).await;

    assert_eq!("https://map.example/api/chat/completions", target);
    assert!(recording.reads.lock().unwrap().is_empty());
}
