use axum::extract::Extension;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::generation;
use super::*;

#[tokio::test]
async fn image_model_precedence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let configured = load(&precedence_source(&base));
    let fixture = Fixture::new(&configured, executor(&configured));

    let body_request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (body_served, body_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(body_request)
    );
    assert_eq!(
        answer(body_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(body_served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("image-model")
    );

    let path_request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (path_served, path_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(path_request)
    );
    assert_eq!(
        answer(path_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(path_served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("path")
    );

    let edit_body_request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (edit_body_served, edit_body_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(edit_body_request)
    );
    assert_eq!(
        answer(edit_body_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(edit_body_served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let edit_path_request = edit_request(
        "/openai/deployments/path/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (edit_path_served, edit_path_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(edit_path_request)
    );
    assert_eq!(
        answer(edit_path_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(edit_path_served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let plain = load(&plain_source(&base));
    let plain_fixture = Fixture::new(&plain, executor(&plain));
    let plain_body_request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (plain_body_served, plain_body_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        plain_fixture.router.clone().oneshot(plain_body_request)
    );
    assert_eq!(
        answer(plain_body_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(plain_body_served.is_some());
    assert_eq!(
        last_model(&plain_fixture.generation.records()).as_deref(),
        Some("body")
    );

    let plain_path_request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (plain_path_served, plain_path_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        plain_fixture.router.clone().oneshot(plain_path_request)
    );
    assert_eq!(
        answer(plain_path_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(plain_path_served.is_some());
    assert_eq!(
        last_model(&plain_fixture.generation.records()).as_deref(),
        Some("path")
    );

    let plain_edit_request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (plain_edit_served, plain_edit_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        plain_fixture.router.clone().oneshot(plain_edit_request)
    );
    assert_eq!(
        answer(plain_edit_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(plain_edit_served.is_some());
    assert_eq!(
        last_model(&plain_fixture.edit.records()).as_deref(),
        Some("body")
    );

    let direct = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let direct_response = generation::handle(
        &plain_fixture.state,
        Some(Extension(caller())),
        Extension(TaskTracker::new()),
        direct,
        Some(String::from("https://evil.example/m")),
    )
    .await;
    let direct_answered = answer(direct_response).await;
    assert_eq!(direct_answered.status, 400);
    assert_eq!(
        error_field(&direct_answered, "type"),
        "invalid_request_error"
    );
    assert_eq!(error_field(&direct_answered, "code"), "400");
}
