use axum::body::Body;
use axum::http::Request;
use betterlite_config::sections::settings::JsonValue;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::*;

#[tokio::test]
async fn image_route_aliases() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    for path in ["/v1/images/generations", "/images/generations"] {
        let request = generation_request(path, r#"{"prompt":"cat","model":"image-model"}"#);
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 200, "{path}");
        assert_eq!(
            header_of(&answered.headers, "x-litellm-version").as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "{path}"
        );
        let body = answered.body.expect("a JSON body");
        assert_eq!(body["created"], 1, "{path}");
        assert_eq!(body["data"][0]["b64_json"], "YQ==", "{path}");
        let captured = served.expect("one provider call");
        assert!(
            captured.head.starts_with("post /v1/images/generations "),
            "{}",
            captured.head
        );
        let sent = json_of(&captured);
        assert_eq!(sent["model"], "dall-e-2");
        assert_eq!(sent["prompt"], "cat");
    }

    let request = generation_request(
        "/openai/deployments/openai/dall-e-2/images/generations",
        r#"{"prompt":"cat"}"#,
    );
    let (served, response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 200);
    let sent = json_of(&served.expect("one provider call"));
    assert_eq!(sent["model"], "dall-e-2");
    assert_eq!(sent["prompt"], "cat");

    for path in ["/v1/images/edits", "/images/edits"] {
        let request = edit_request(
            path,
            &[
                ("model", None, "image-model"),
                ("prompt", None, "change"),
                ("image", Some("a.png"), "abc"),
            ],
        );
        let (served, response) = tokio::join!(
            provider(&listener, (200, ANSWER)),
            fixture.router.clone().oneshot(request)
        );
        let answered = answer(response.expect("the route answers")).await;
        assert_eq!(answered.status, 200, "{path}");
        assert_eq!(
            header_of(&answered.headers, "x-litellm-version").as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "{path}"
        );
        let body = answered.body.expect("a JSON body");
        assert_eq!(body["data"][0]["b64_json"], "YQ==", "{path}");
        let captured = served.expect("one provider call");
        assert!(
            captured.head.starts_with("post /v1/images/edits "),
            "{}",
            captured.head
        );
        let form = form_of(&captured);
        assert_eq!(field_text(&form, "model").as_deref(), Some("dall-e-2"));
        assert_eq!(field_text(&form, "prompt").as_deref(), Some("change"));
        // dall-e-2 is the DALL-E-2 family, whose image field is the singular spelling;
        // the proxy's BytesIO buffers upload under the SDK's own name, not the client's
        assert_eq!(
            uploads_of(&form),
            [(
                String::from("image"),
                String::from("image.png"),
                b"abc".to_vec()
            )]
        );
    }

    let deployment_edit_request = edit_request(
        "/openai/deployments/gpt-image-1/images/edits",
        &[("prompt", None, "change"), ("image", Some("a.png"), "abc")],
    );
    let (deployment_served, deployment_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(deployment_edit_request)
    );
    let deployment_answered = answer(deployment_response.expect("the route answers")).await;
    assert_eq!(deployment_answered.status, 200);
    let form = form_of(&deployment_served.expect("one provider call"));
    assert_eq!(field_text(&form, "model").as_deref(), Some("gpt-image-1"));
    assert_eq!(
        uploads_of(&form),
        [(
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    for path in [
        "/v1/images/generations",
        "/images/generations",
        "/v1/images/edits",
        "/images/edits",
    ] {
        let request = Request::get(path)
            .extension(TaskTracker::new())
            .body(Body::empty())
            .expect("the request");
        let response = fixture
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("the route answers");
        assert_eq!(response.status().as_u16(), 405, "{path}");
        assert_eq!(
            header_of(response.headers(), "allow").as_deref(),
            Some("POST")
        );
    }

    let variations_request = Request::post("/v1/images/variations")
        .extension(TaskTracker::new())
        .body(Body::empty())
        .expect("the request");
    let variations_response = fixture
        .router
        .clone()
        .oneshot(variations_request)
        .await
        .expect("the route answers");
    assert_eq!(variations_response.status().as_u16(), 404);
}

#[tokio::test]
async fn edit_provider_failure_keeps_only_its_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let request = edit_request(
        "/v1/images/edits",
        &[
            ("model", None, "gpt-image-1"),
            ("prompt", None, "paint"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (served, response) = tokio::join!(
        provider(
            &listener,
            (
                400,
                r#"{"error":{"message":"refused","type":"provider_type","code":"provider_code"}}"#
            )
        ),
        fixture.router.clone().oneshot(request)
    );
    let answered = answer(response.expect("the route answers")).await;
    assert_eq!(answered.status, 400);
    assert_eq!(error_field(&answered, "type"), "invalid_request_error");
    assert_eq!(error_field(&answered, "param"), JsonValue::Null);
    assert_eq!(error_field(&answered, "code"), "400");
    assert!(served.is_some());
}
