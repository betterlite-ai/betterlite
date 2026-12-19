use std::collections::BTreeMap;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_error::proxy_exception::ProxyException;
use rstest::rstest;
use tower::ServiceExt as _;

use super::support::{
    FACTORY_BODY, TEST_KEY, TestDeps, auth_json, call, detail_text, error_message, header_text,
    request, text,
};

const QUEUE_BASE: &str = "https://queue.example/fal";
const DEFAULT_QUEUE_BASE: &str = "https://queue.fal.run";

#[tokio::test]
async fn fal_route_builds_the_target_from_the_configured_queue_base() {
    let mut deps = TestDeps::default().with_fal_queue_base(QUEUE_BASE);
    deps.prices.push((
        "fal_ai/fal-ai/flux/schnell",
        r#"{"litellm_provider": "fal_ai", "output_cost_per_image": 0.5}"#,
    ));
    let app = deps.app();
    let (status, body) = call(
        &app,
        request("GET", "/fal_ai/fal-ai/flux/schnell", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(text(&body), FACTORY_BODY);
    let calls = deps.routes.calls();
    assert_eq!(calls.len(), 1);
    let recorded = &calls[0];
    assert_eq!(recorded.endpoint, "fal-ai/flux/schnell");
    assert_eq!(recorded.target, format!("{QUEUE_BASE}/fal-ai/flux/schnell"));
    assert_eq!(recorded.custom_llm_provider.as_deref(), Some("fal_ai"));
    assert_eq!(recorded.is_streaming_request, Some(false));
    assert_eq!(recorded.timeout, None);
    assert_eq!(recorded.method, "GET");
    assert_eq!(recorded.uri, "/fal_ai/fal-ai/flux/schnell");
    assert_eq!(recorded.subpath, None);
    assert_eq!(recorded.auth, auth_json());
    assert_eq!(
        header_text(&recorded.headers, "authorization"),
        Some(format!("Key {TEST_KEY}"))
    );
    assert_eq!(deps.credentials.calls().len(), 1);
}

#[tokio::test]
async fn fal_route_uses_the_default_queue_base() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/requests/abc",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        deps.routes.calls()[0].target,
        format!("{DEFAULT_QUEUE_BASE}/fal-ai/flux/requests/abc")
    );
}

#[tokio::test]
async fn fal_route_answers_the_factory_exception() {
    let deps = TestDeps::default();
    deps.routes.fail_with(ProxyException {
        message: "the upstream refused".to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: Some("model".to_owned()),
        code: "429".to_owned(),
        openai_code: Some("429".to_owned()),
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "call-1".to_owned())]),
        provider_specific_fields: BTreeMap::new(),
    });
    let app = deps.app();
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            "/fal_ai/fal-ai/flux/requests/abc",
            None,
            b"",
            None,
        ))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        header_text(response.headers(), "x-litellm-call-id"),
        Some("call-1".to_owned())
    );
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    assert_eq!(error_message(&body), "the upstream refused");
}

#[tokio::test]
async fn fal_route_answers_401_without_a_key() {
    let deps = TestDeps::default().without_key();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request("GET", "/fal_ai/fal-ai/flux/schnell", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        detail_text(&body),
        "FAL_AI_API_KEY is not set and no fal_ai pass-through deployment credentials are configured"
    );
    assert!(deps.routes.calls().is_empty());
    assert_eq!(deps.credentials.calls()[0].provider, "fal_ai");
}

#[tokio::test]
async fn fal_route_checks_the_key_before_the_price() {
    let deps = TestDeps::default().without_key();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/unpriced",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn fal_route_answers_400_for_an_unpriced_request() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/unpriced",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        detail_text(&body),
        "fal_ai/fal-ai/unpriced has no pricing entry for this request; only priced Fal requests can be submitted through /fal_ai"
    );
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn fal_route_forwards_a_priced_request() {
    let mut deps = TestDeps::default();
    deps.prices.push((
        "fal_ai/fal-ai/flux/schnell",
        r#"{"litellm_provider": "fal_ai", "output_cost_per_image": 0.5}"#,
    ));
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/schnell",
            Some("application/json"),
            br#"{"num_images": 2}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(text(&body), FACTORY_BODY);
    assert_eq!(
        header_text(&deps.routes.calls()[0].headers, "authorization"),
        Some(format!("Key {TEST_KEY}"))
    );
}

#[tokio::test]
async fn fal_route_prices_a_request_by_its_resolution_field() {
    let mut deps = TestDeps::default();
    deps.prices.push((
        "fal_ai/fal-ai/flux/schnell",
        r#"{"litellm_provider": "fal_ai", "output_cost_per_image_1080p": 0.2}"#,
    ));
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/schnell",
            Some("application/json"),
            br#"{"resolution": "1080p"}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[tokio::test]
async fn fal_route_prices_the_endpoint_under_the_fal_ai_provider() {
    let mut deps = TestDeps::default();
    deps.prices.push((
        "fal-ai/flux/schnell",
        r#"{"litellm_provider": "fal_ai", "output_cost_per_image": 0.5}"#,
    ));
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/schnell",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(deps.routes.calls().is_empty());
}

#[rstest]
#[case::a_middle_segment("/fal_ai/fal-ai/flux/requests/abc")]
#[case::a_leading_segment("/fal_ai/fal-ai/requests/flux/schnell")]
#[tokio::test]
async fn fal_route_skips_the_price_check_for_requests_paths(#[case] uri: &str) {
    let mut deps = TestDeps::default();
    deps.prices.push((
        "fal_ai/fal-ai/flux/schnell",
        r#"{"litellm_provider": "fal_ai", "output_cost_per_image": 0.5}"#,
    ));
    let app = deps.app();
    let (status, _) = call(
        &app,
        request("POST", uri, Some("application/json"), b"{}", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls().len(), 1);
}

#[tokio::test]
async fn fal_route_answers_400_for_a_non_object_body() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/schnell",
            Some("application/json"),
            b"[]",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error_message(&body),
        "the request body must be a JSON object"
    );
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn fal_route_answers_400_for_an_invalid_json_body() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/fal_ai/fal-ai/flux/schnell",
            Some("application/json"),
            b"{\"num_images\":",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&body), "the request body is not valid JSON");
    assert!(deps.routes.calls().is_empty());
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn fal_route_accepts_every_listed_method(#[case] method: &str) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(method, "/fal_ai/fal-ai/flux/requests/abc", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].method, method);
}
