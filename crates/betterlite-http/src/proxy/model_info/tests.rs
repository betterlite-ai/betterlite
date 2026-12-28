#![cfg(test)]

use std::error::Error as _;
use std::time::Duration;

use betterlite_models::lemonade_model_metadata::{ModelInfoClient as _, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::HF_CONFIG_BODY_LIMIT;
use betterlite_models::ollama_model_metadata::{OllamaTransport as _, ShowBody, ShowRequest};
use secrecy::SecretString;

use super::ModelInfoFetchError;
use crate::proxy::tests::{Server, default_client, reply, serve};
use crate::proxy::transport_error::TransportError;

fn request(server: &Server) -> ModelInfoRequest {
    ModelInfoRequest {
        url: server
            .base
            .join("org/model/raw/main/config.json")
            .unwrap()
            .to_string(),
        headers: Vec::new(),
        timeout: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn get_maps_the_response() {
    let server = serve(
        b"HTTP/1.1 404 Missing\r\nX-Tag: a\r\nX-Tag: b\r\nX-Bad: \xff\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
        Duration::ZERO,
    ).await;
    let mut client = default_client();
    assert_eq!(client.limits.body_bytes, HF_CONFIG_BODY_LIMIT);
    client.limits.body_bytes = 2;
    let response = client.get(&request(&server)).await.unwrap();
    assert_eq!(response.status, 404);
    assert_eq!(response.headers["x-tag"], ["a", "b"]);
    assert!(!response.headers.contains_key("x-bad"));
    assert_eq!(response.body, b"{}");
}

#[tokio::test]
async fn get_sends_the_request_headers() {
    let server = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let mut query = request(&server);
    query
        .headers
        .push(("Authorization", SecretString::from("Bearer sample")));
    default_client().get(&query).await.unwrap();
    let head = server.heads.lock().unwrap().pop().unwrap();
    assert!(head.starts_with("GET /org/model/raw/main/config.json HTTP/1.1\r\n"));
    assert!(head.contains("\r\nauthorization: Bearer sample\r\n"));
}

#[tokio::test]
async fn get_uses_the_request_deadline() {
    let server = serve(
        reply(&["200 OK", "content-length: 0"], b""),
        Duration::from_secs(2),
    )
    .await;
    let mut query = request(&server);
    query.timeout = Duration::from_millis(300);
    let error = default_client().get(&query).await.unwrap_err();
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::Deadline(_))
    ));
}

#[tokio::test]
async fn get_follows_a_redirect() {
    let server = serve(
        reply(&["302 Found", "Location: /again", "content-length: 0"], b""),
        Duration::ZERO,
    )
    .await;
    let error = default_client().get(&request(&server)).await.unwrap_err();
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::TooManyRedirects { .. })
    ));
    assert!(
        server
            .heads
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .starts_with("GET /again ")
    );
}

#[tokio::test]
async fn get_bounds_the_body() {
    let server = serve(
        reply(&["200 OK", "content-length: 2"], b"{}"),
        Duration::ZERO,
    )
    .await;
    let mut client = default_client();
    client.limits.body_bytes = 1;
    let error = client.get(&request(&server)).await.unwrap_err();
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::BodyTooLarge { limit: 1 })
    ));
}

#[tokio::test]
async fn invalid_inputs_never_send() {
    let server = serve(Vec::new(), Duration::ZERO).await;
    let client = default_client();
    let mut query = request(&server);
    query
        .headers
        .push(("bad name", SecretString::from("example")));
    let name_error = client.get(&query).await.unwrap_err();
    assert!(
        matches!(&name_error, ModelInfoFetchError::HeaderName { name, source } if name == "bad name" && !source.to_string().is_empty())
    );
    assert!(name_error.source().is_some());
    query.headers = vec![("x-key", SecretString::from("secret\n"))];
    let error = client.get(&query).await.unwrap_err();
    assert!(!format!("{error:?}").contains("secret"));
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::InvalidHeader { .. })
    ));
    query.headers.clear();
    query.url = "bad url".to_owned();
    assert!(matches!(
        client.get(&query).await,
        Err(ModelInfoFetchError::Url(_))
    ));
    assert!(server.heads.lock().unwrap().is_empty());
}

fn show_request(base: &str) -> ShowRequest {
    ShowRequest {
        url: format!("{base}api/show"),
        body: ShowBody {
            name: "test-runtime".to_owned(),
        },
        headers: vec![("Authorization", SecretString::from("Bearer sample"))],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn post_show_sends_json_and_reads_response() {
    let server = serve(
        reply(&["200 OK", "content-length: 2"], b"{}"),
        Duration::ZERO,
    )
    .await;
    let client = default_client();
    let response = client
        .post_show(&show_request(server.base.as_str()))
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"{}");
    let head = server.heads.lock().unwrap().pop().unwrap();
    assert!(head.starts_with("POST /api/show HTTP/1.1\r\n"));
    assert!(head.contains("\r\nauthorization: Bearer sample\r\n"));
    assert!(head.contains("\r\ncontent-type: application/json\r\n"));
    assert!(head.ends_with(r#"{"name":"test-runtime"}"#));
}

#[tokio::test(flavor = "multi_thread")]
async fn post_show_follows_a_redirect() {
    let server = serve(
        reply(&["302 Found", "Location: /again", "content-length: 0"], b""),
        Duration::ZERO,
    )
    .await;
    let client = default_client();
    let error = client
        .post_show(&show_request(server.base.as_str()))
        .unwrap_err();
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::TooManyRedirects { .. })
    ));
    assert!(
        server
            .heads
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .starts_with("GET /again ")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn post_show_bounds_the_body() {
    let server = serve(
        reply(&["200 OK", "content-length: 2"], b"{}"),
        Duration::ZERO,
    )
    .await;
    let mut client = default_client();
    client.limits.body_bytes = 1;
    let error = client
        .post_show(&show_request(server.base.as_str()))
        .unwrap_err();
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::BodyTooLarge { limit: 1 })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn post_show_invalid_inputs_never_send() {
    let server = serve(Vec::new(), Duration::ZERO).await;
    let client = default_client();
    let mut query = show_request(server.base.as_str());
    query
        .headers
        .push(("bad name", SecretString::from("example")));
    let name_error = client.post_show(&query).unwrap_err();
    assert!(
        matches!(&name_error, ModelInfoFetchError::HeaderName { name, source } if name == "bad name" && !source.to_string().is_empty())
    );
    query.headers = vec![("x-key", SecretString::from("secret\n"))];
    let error = client.post_show(&query).unwrap_err();
    assert!(!format!("{error:?}").contains("secret"));
    assert!(matches!(
        error,
        ModelInfoFetchError::Transport(TransportError::InvalidHeader { .. })
    ));
    query.headers.clear();
    query.url = "bad url".to_owned();
    assert!(matches!(
        client.post_show(&query),
        Err(ModelInfoFetchError::Url(_))
    ));
    assert!(server.heads.lock().unwrap().is_empty());
}
