use axum::body::Body;
use axum::http::Request;
use betterlite_config::sections::settings::JsonValue;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::*;

fn anonymous_generation_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .extension(TaskTracker::new())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn anonymous_edit_request(path: &str) -> Request<Body> {
    let (content_type, body) = multipart(&[("model", None, "gpt-image-1")]);
    Request::post(path)
        .header("content-type", content_type)
        .extension(TaskTracker::new())
        .body(Body::from(body))
        .expect("the request")
}

fn wrong_key_generation_request(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .header("authorization", "Bearer sk-wrong")
        .extension(TaskTracker::new())
        .body(Body::from(body.to_owned()))
        .expect("the request")
}

fn wrong_key_edit_request(path: &str) -> Request<Body> {
    let (content_type, body) = multipart(&[
        ("model", None, "gpt-image-1"),
        ("prompt", None, "paint"),
        ("image", Some("a.png"), "abc"),
    ]);
    Request::post(path)
        .header("content-type", content_type)
        .header("authorization", "Bearer sk-wrong")
        .extension(TaskTracker::new())
        .body(Body::from(body))
        .expect("the request")
}

#[tokio::test]
async fn image_auth_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/openai/deployments/openai/dall-e-2/images/generations",
    ] {
        let request =
            anonymous_generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 401, "{path}");
        assert_eq!(error_field(&answered, "type"), "auth_error", "{path}");
        assert_eq!(error_field(&answered, "param"), "None", "{path}");
        assert_eq!(error_field(&answered, "code"), "401", "{path}");
        assert!(served.is_none(), "{path}");
    }
    for path in [
        "/v1/images/edits",
        "/images/edits",
        "/openai/deployments/gpt-image-1/images/edits",
    ] {
        let request = anonymous_edit_request(path);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 401, "{path}");
        assert_eq!(error_field(&answered, "type"), "auth_error", "{path}");
        assert_eq!(error_field(&answered, "param"), "None", "{path}");
        assert_eq!(error_field(&answered, "code"), "401", "{path}");
        assert!(served.is_none(), "{path}");
    }

    // a key no database can resolve answers the shared auth path's no-db failure, not a 401
    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/openai/deployments/openai/dall-e-2/images/generations",
    ] {
        let request =
            wrong_key_generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 400, "{path}");
        assert_eq!(error_field(&answered, "type"), "no_db_connection", "{path}");
        assert_eq!(error_field(&answered, "param"), JsonValue::Null, "{path}");
        assert_eq!(error_field(&answered, "code"), "400", "{path}");
        assert!(served.is_none(), "{path}");
    }
    for path in [
        "/v1/images/edits",
        "/images/edits",
        "/openai/deployments/gpt-image-1/images/edits",
    ] {
        let request = wrong_key_edit_request(path);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 400, "{path}");
        assert_eq!(error_field(&answered, "type"), "no_db_connection", "{path}");
        assert_eq!(error_field(&answered, "param"), JsonValue::Null, "{path}");
        assert_eq!(error_field(&answered, "code"), "400", "{path}");
        assert!(served.is_none(), "{path}");
    }

    let valid_generation_request = generation_request(
        "/v1/images/generations",
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (valid_generation_served, valid_generation_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(valid_generation_request)
    );
    assert_eq!(
        answer(valid_generation_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(valid_generation_served.is_some());

    let valid_edit_request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (valid_edit_served, valid_edit_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(valid_edit_request)
    );
    assert_eq!(
        answer(valid_edit_response.expect("the route answers"))
            .await
            .status,
        200
    );
    assert!(valid_edit_served.is_some());
}
