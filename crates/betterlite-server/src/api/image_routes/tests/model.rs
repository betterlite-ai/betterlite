use axum::body::Body;
use axum::extract::Extension;
use axum::http::Request;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;

use super::super::generation;
use super::*;

const BODY_MODEL: &str = r#"{"prompt":"cat","model":"body"}"#;

const EDIT_PARTS: [(&str, Option<&str>, &str); 3] = [
    ("model", None, "body"),
    ("prompt", None, "change"),
    ("image", Some("a.png"), "abc"),
];

#[derive(Clone, Copy)]
enum Asked {
    Generation,
    Edit,
}

#[tokio::test]
async fn image_model_precedence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));

    let configured = precedence_source(&base);
    precedence_case(
        &listener,
        &configured,
        "image-model",
        "complete",
        "complete",
    )
    .await;
    let plain = plain_source(&base);
    precedence_case(&listener, &plain, "body", "body", "path").await;
}

async fn precedence_case(
    listener: &TcpListener,
    source: &str,
    generation_expected: &str,
    edit_expected: &str,
    deployment_edit_expected: &str,
) {
    let config = load(source);
    let fixture = Fixture::new(&config, executor(&config));
    generation_case(
        &fixture,
        listener,
        "/v1/images/generations",
        generation_expected,
    )
    .await;
    generation_case(
        &fixture,
        listener,
        "/openai/deployments/path/images/generations",
        "path",
    )
    .await;
    edit_case(&fixture, listener, "/v1/images/edits", edit_expected).await;
    edit_case(
        &fixture,
        listener,
        "/openai/deployments/path/images/edits",
        deployment_edit_expected,
    )
    .await;
    direct_rejected(&fixture).await;
}

async fn generation_case(fixture: &Fixture, listener: &TcpListener, path: &str, expected: &str) {
    let request = generation_request(path, BODY_MODEL);
    model_reaches_the_provider(fixture, listener, request, expected, Asked::Generation).await;
}

async fn edit_case(fixture: &Fixture, listener: &TcpListener, path: &str, expected: &str) {
    let request = edit_request(path, &EDIT_PARTS);
    model_reaches_the_provider(fixture, listener, request, expected, Asked::Edit).await;
}

async fn model_reaches_the_provider(
    fixture: &Fixture,
    listener: &TcpListener,
    request: Request<Body>,
    expected: &str,
    asked: Asked,
) {
    let (served, answered) = exchange(fixture, listener, request, (200, ANSWER)).await;
    assert_eq!(answered.status, 200);
    assert!(served.is_some());
    let records = match asked {
        Asked::Generation => fixture.generation.records(),
        Asked::Edit => fixture.edit.records(),
    };
    assert_eq!(last_model(&records).as_deref(), Some(expected));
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
