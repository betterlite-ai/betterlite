#![cfg(test)]

pub(crate) mod support;

use axum::http::StatusCode;
use rstest::rstest;

use self::support::{
    ADMIN_KEY, Fixture, REGISTER_BODY, TEAM_KEY, admin, call, context, error_text, get, post, send,
};
use super::RejectMcpServerRequest;
use super::pinning::PIN_PATH;
use super::review::{APPROVE_PATH, REJECT_PATH};
use super::submissions::{REGISTER_PATH, SUBMISSIONS_PATH};

const TEAM_REQUIRED: &str =
    "Registration requires an API key associated with a team. Use a team-scoped key.";

#[rstest]
#[case("GET", SUBMISSIONS_PATH, ADMIN_KEY, "", StatusCode::OK)]
#[case("POST", REGISTER_PATH, TEAM_KEY, REGISTER_BODY, StatusCode::CREATED)]
#[case("POST", PIN_PATH, ADMIN_KEY, "", StatusCode::NOT_FOUND)]
#[case("DELETE", PIN_PATH, ADMIN_KEY, "", StatusCode::NOT_FOUND)]
#[case("PUT", APPROVE_PATH, ADMIN_KEY, "", StatusCode::NOT_FOUND)]
#[case("PUT", REJECT_PATH, ADMIN_KEY, "{}", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn routes_expose_the_six_method_and_path_pairs(
    #[case] method: &str,
    #[case] path: &str,
    #[case] key: &str,
    #[case] body: &str,
    #[case] expected: StatusCode,
) {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        send(method, path, Some(&context(key)), body),
    )
    .await;
    assert_eq!(reply.status(), expected);
}

#[rstest]
#[case("POST", SUBMISSIONS_PATH)]
#[case("GET", REGISTER_PATH)]
#[case("GET", PIN_PATH)]
#[case("GET", APPROVE_PATH)]
#[case("GET", REJECT_PATH)]
#[tokio::test]
async fn other_methods_answer_405(#[case] method: &str, #[case] path: &str) {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), send(method, path, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn unknown_paths_answer_404() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get("/v1/mcp/server/unknown", Some(&admin())),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn routes_without_a_context_fall_back_to_the_default_auth() {
    let fixture = Fixture::new();
    let submissions = call(fixture.router(), get(SUBMISSIONS_PATH, None)).await;
    assert_eq!(submissions.status(), StatusCode::FORBIDDEN);
    let pinned = call(fixture.router(), post(PIN_PATH, None, "")).await;
    assert_eq!(pinned.status(), StatusCode::FORBIDDEN);
    let registered = call(fixture.router(), post(REGISTER_PATH, None, REGISTER_BODY)).await;
    assert_eq!(registered.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&registered), TEAM_REQUIRED);
}

#[rstest]
#[case("{}", None)]
#[case(r#"{"review_notes":null}"#, None)]
#[case(r#"{"review_notes":"later"}"#, Some("later"))]
#[case(r#"{"review_notes":"later","ignored":true}"#, Some("later"))]
fn reject_requests_default_their_notes(#[case] body: &str, #[case] expected: Option<&str>) {
    let request: RejectMcpServerRequest = serde_json::from_str(body).unwrap();
    assert_eq!(request.review_notes.as_deref(), expected);
}
