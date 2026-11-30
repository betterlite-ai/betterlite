use axum::http::StatusCode;
use rstest::rstest;

use super::support::{TestDeps, call, detail_text, request};
use crate::pass_through_logging::tinyfish::resolve_tinyfish_api_base;

const ALLOWED_LIST: &str = "Allowed: POST /v1/automation/run, POST /v1/automation/run-async, POST /v1/automation/run-sse, GET /v1/runs/{id}, POST /v1/runs/{id}/cancel.";

#[rstest]
#[case::run("POST", "/tinyfish/v1/automation/run", "v1/automation/run")]
#[case::run_async("POST", "/tinyfish/v1/automation/run-async", "v1/automation/run-async")]
#[case::run_sse("POST", "/tinyfish/v1/automation/run-sse", "v1/automation/run-sse")]
#[case::run_status("GET", "/tinyfish/v1/runs/run-1", "v1/runs/run-1")]
#[case::cancel("POST", "/tinyfish/v1/runs/run-1/cancel", "v1/runs/run-1/cancel")]
#[tokio::test]
async fn tinyfish_gate_forwards_allowed_endpoints(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] endpoint: &str,
) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(&app, request(method, uri, None, b"", None)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let calls = deps.routes.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].endpoint, endpoint);
    let base = resolve_tinyfish_api_base();
    assert_eq!(calls[0].target, format!("{base}/{endpoint}"));
}

#[rstest]
#[case::the_run_list("GET", "/tinyfish/v1/runs", "GET /v1/runs")]
#[case::a_query_is_dropped("GET", "/tinyfish/v1/runs?trace=1", "GET /v1/runs")]
#[case::a_vault_path("POST", "/tinyfish/v1/vault/items", "POST /v1/vault/items")]
#[case::a_profile_path("GET", "/tinyfish/v1/profiles/p1", "GET /v1/profiles/p1")]
#[case::a_dot_segment("GET", "/tinyfish/v1/runs/..", "GET /v1/runs/..")]
#[tokio::test]
async fn tinyfish_gate_answers_403_for_every_disallowed_endpoint(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] disallowed: &str,
) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(&app, request(method, uri, None, b"", None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        detail_text(&body),
        format!(
            "{disallowed} is not an allowed TinyFish Agent passthrough endpoint. {ALLOWED_LIST}"
        )
    );
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn tinyfish_gate_checks_the_allow_list_before_the_body_and_the_key() {
    let deps = TestDeps::default().without_key();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/vault/items",
            Some("text/plain"),
            b"not json",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}

#[rstest]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn tinyfish_gate_answers_405_for_other_methods(#[case] method: &str) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(method, "/tinyfish/v1/automation/run", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(deps.credentials.calls().is_empty());
    assert!(deps.routes.calls().is_empty());
}
