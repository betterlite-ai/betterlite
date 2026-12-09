use axum::extract::Extension;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;

use super::super::generation;
use super::*;

const BODY_MODEL: &str = r#"{"prompt":"cat","model":"body"}"#;

#[tokio::test]
async fn image_model_precedence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));

    configured_precedence(&listener, &base).await;
    plain_precedence(&listener, &base).await;
}

async fn configured_precedence(listener: &TcpListener, base: &str) {
    let configured = load(&precedence_source(base));
    let fixture = Fixture::new(&configured, executor(&configured));

    generation_model(&fixture, listener, "/v1/images/generations", "image-model").await;
    generation_model(
        &fixture,
        listener,
        "/openai/deployments/path/images/generations",
        "path",
    )
    .await;
    edit_model(&fixture, listener, "/v1/images/edits", "complete").await;
    edit_model(
        &fixture,
        listener,
        "/openai/deployments/path/images/edits",
        "complete",
    )
    .await;
}

async fn plain_precedence(listener: &TcpListener, base: &str) {
    let plain = load(&plain_source(base));
    let fixture = Fixture::new(&plain, executor(&plain));

    generation_model(&fixture, listener, "/v1/images/generations", "body").await;
    generation_model(
        &fixture,
        listener,
        "/openai/deployments/path/images/generations",
        "path",
    )
    .await;
    edit_model(&fixture, listener, "/v1/images/edits", "body").await;
    direct_rejected(&fixture).await;
}

async fn generation_model(fixture: &Fixture, listener: &TcpListener, path: &str, expected: &str) {
    let request = generation_request(path, BODY_MODEL);
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 200);
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some(expected)
    );
}

async fn edit_model(fixture: &Fixture, listener: &TcpListener, path: &str, expected: &str) {
    let request = edit_request(
        path,
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 200);
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some(expected)
    );
}

async fn direct_rejected(fixture: &Fixture) {
    let request = generation_request("/v1/images/generations", BODY_MODEL);
    let response = Box::pin(generation::handle(
        &fixture.state,
        Some(Extension(caller())),
        Extension(TaskTracker::new()),
        request,
        Some(String::from("https://evil.example/m")),
    ))
    .await;
    let answered = answer(response).await;
    assert_eq!(answered.status, 400);
    assert_eq!(error_field(&answered, "type"), "invalid_request_error");
    assert_eq!(error_field(&answered, "code"), "400");
}
