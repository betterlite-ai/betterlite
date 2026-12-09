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

    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("image-model")
    );

    let request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("path")
    );

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let request = edit_request(
        "/openai/deployments/path/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.edit.records()).as_deref(),
        Some("complete")
    );

    let plain = load(&plain_source(&base));
    let fixture = Fixture::new(&plain, executor(&plain));
    let request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("body")
    );

    let request = generation_request(
        "/openai/deployments/path/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(
        last_model(&fixture.generation.records()).as_deref(),
        Some("path")
    );

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "body"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    assert_eq!(
        answer(response.expect("the route answers")).await.status,
        200
    );
    assert!(served.is_some());
    assert_eq!(last_model(&fixture.edit.records()).as_deref(), Some("body"));

    let direct = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"body"}"#,
    );
    let response = generation::handle(
        &fixture.state,
        Some(Extension(caller())),
        Extension(TaskTracker::new()),
        direct,
        Some(String::from("https://evil.example/m")),
    )
    .await;
    let answered = answer(response).await;
    assert_eq!(answered.status, 400);
    assert_eq!(error_field(&answered, "type"), "invalid_request_error");
    assert_eq!(error_field(&answered, "code"), "400");
}
