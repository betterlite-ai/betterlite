use axum::body::Body;
use axum::http::Request;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::*;

async fn get_is_method_not_allowed(fixture: &Fixture, path: &str) {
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

#[rstest]
#[case::v1("/v1")]
#[case::plain("")]
#[tokio::test]
async fn image_route_aliases(#[case] prefix: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let config = load(&config_source(&base));
    let fixture = Fixture::new(&config, executor(&config));

    let generation_path = format!("{prefix}/images/generations");
    let alias_request = generation_request(
        &generation_path,
        r#"{"prompt":"cat","model":"image-model"}"#,
    );
    let (alias_served, alias_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(alias_request)
    );
    let alias_answered = answer(alias_response.expect("the route answers")).await;
    assert_eq!(alias_answered.status, 200, "{generation_path}");
    assert_eq!(
        header_of(&alias_answered.headers, "x-litellm-version").as_deref(),
        Some(env!("CARGO_PKG_VERSION")),
        "{generation_path}"
    );
    let alias_body = alias_answered.body.expect("a JSON body");
    assert_eq!(alias_body["created"], 1, "{generation_path}");
    assert_eq!(
        alias_body["data"][0]["b64_json"], "YQ==",
        "{generation_path}"
    );
    let alias_captured = alias_served.expect("one provider call");
    assert!(
        alias_captured
            .head
            .starts_with("post /v1/images/generations "),
        "{}",
        alias_captured.head
    );
    let alias_sent = json_of(&alias_captured);
    assert_eq!(alias_sent["model"], "dall-e-2");
    assert_eq!(alias_sent["prompt"], "cat");

    let deployment_request = generation_request(
        "/openai/deployments/openai/dall-e-2/images/generations",
        r#"{"prompt":"cat"}"#,
    );
    let (deployment_served, deployment_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(deployment_request)
    );
    let deployment_answered = answer(deployment_response.expect("the route answers")).await;
    assert_eq!(deployment_answered.status, 200);
    let deployment_sent = json_of(&deployment_served.expect("one provider call"));
    assert_eq!(deployment_sent["model"], "dall-e-2");
    assert_eq!(deployment_sent["prompt"], "cat");

    let edit_path = format!("{prefix}/images/edits");
    let edit_alias_request = edit_request(
        &edit_path,
        &[
            ("model", None, "image-model"),
            ("prompt", None, "change"),
            ("image", Some("a.png"), "abc"),
        ],
    );
    let (edit_alias_served, edit_alias_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(edit_alias_request)
    );
    let edit_alias_answered = answer(edit_alias_response.expect("the route answers")).await;
    assert_eq!(edit_alias_answered.status, 200, "{edit_path}");
    assert_eq!(
        header_of(&edit_alias_answered.headers, "x-litellm-version").as_deref(),
        Some(env!("CARGO_PKG_VERSION")),
        "{edit_path}"
    );
    let edit_alias_body = edit_alias_answered.body.expect("a JSON body");
    assert_eq!(
        edit_alias_body["data"][0]["b64_json"], "YQ==",
        "{edit_path}"
    );
    let edit_alias_captured = edit_alias_served.expect("one provider call");
    assert!(
        edit_alias_captured
            .head
            .starts_with("post /v1/images/edits "),
        "{}",
        edit_alias_captured.head
    );
    let edit_alias_form = form_of(&edit_alias_captured);
    assert_eq!(
        field_text(&edit_alias_form, "model").as_deref(),
        Some("dall-e-2")
    );
    assert_eq!(
        field_text(&edit_alias_form, "prompt").as_deref(),
        Some("change")
    );
    // dall-e-2 is the DALL-E-2 family, so the singular image field carries the proxy's own buffer name
    assert_eq!(
        uploads_of(&edit_alias_form),
        [(
            String::from("image"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    let deployment_edit_request = edit_request(
        "/openai/deployments/gpt-image-1/images/edits",
        &[("prompt", None, "change"), ("image", Some("a.png"), "abc")],
    );
    let (deployment_edit_served, deployment_edit_response) = tokio::join!(
        provider(&listener, (200, ANSWER)),
        fixture.router.clone().oneshot(deployment_edit_request)
    );
    let deployment_edit_answered =
        answer(deployment_edit_response.expect("the route answers")).await;
    assert_eq!(deployment_edit_answered.status, 200);
    let deployment_edit_form = form_of(&deployment_edit_served.expect("one provider call"));
    assert_eq!(
        field_text(&deployment_edit_form, "model").as_deref(),
        Some("gpt-image-1")
    );
    assert_eq!(
        uploads_of(&deployment_edit_form),
        [(
            String::from("image[]"),
            String::from("image.png"),
            b"abc".to_vec()
        )]
    );

    get_is_method_not_allowed(&fixture, "/v1/images/generations").await;
    get_is_method_not_allowed(&fixture, "/images/generations").await;
    get_is_method_not_allowed(&fixture, "/v1/images/edits").await;
    get_is_method_not_allowed(&fixture, "/images/edits").await;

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
