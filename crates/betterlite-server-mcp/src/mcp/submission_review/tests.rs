#![cfg(test)]

pub(crate) mod support;

use axum::http::StatusCode;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::registry_reload::ports::ToolListError;
use betterlite_mcp::server_payload::{PayloadError, RequestError};
use rstest::rstest;

use self::support::{
    ADMIN_KEY, Fixture, INTERNAL_KEY, REGISTER_BODY, TEAM_KEY, admin, call, context, error_text,
    get, post, send,
};
use betterlite_server_management::management_effects::fixtures::transports::SpanHook;

use super::pinning::PIN_PATH;
use super::review::{APPROVE_PATH, REJECT_PATH};
use super::submissions::{REGISTER_PATH, SUBMISSIONS_PATH};
use super::{CatalogFetchError, RejectMcpServerRequest, ReviewError};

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
#[case(r#"{"review_notes":""}"#, Some(""))]
#[case(r#"{"review_notes":"later","ignored":true}"#, Some("later"))]
fn reject_requests_default_their_notes(#[case] body: &str, #[case] expected: Option<&str>) {
    let request: RejectMcpServerRequest = serde_json::from_str(body).unwrap();
    assert_eq!(request.review_notes.as_deref(), expected);
}

// The failure span takes LiteLLM's exception class and status; nothing on the route response shows them
#[rstest]
#[case(ReviewError::InvalidBody { source: RequestError::Value(String::from("boom")) }, "RequestValidationError", Some(422))]
#[case(ReviewError::TeamRequired, "HTTPException", Some(400))]
#[case(ReviewError::Payload(PayloadError::SeparatorInName { separator: String::from("-"), name: String::from("bad-name") }), "HTTPException", Some(400))]
#[case(ReviewError::NotFound { server_id: String::from("srv") }, "HTTPException", Some(404))]
#[case(ReviewError::Catalog(CatalogFetchError::Exception { status: StatusCode::BAD_GATEWAY, message: String::from("upstream unreachable"), source: ToolListError::Failed(String::from("upstream unreachable")) }), "HTTPException", Some(502))]
#[case(ReviewError::Catalog(CatalogFetchError::Failed { source: ToolListError::Failed(String::from("upstream unreachable")) }), "Exception", None)]
#[case(ReviewError::Store(McpTableError::MissingServerId), "Exception", None)]
fn failure_facts_name_the_exception_class_and_status(
    #[case] error: ReviewError,
    #[case] class_name: &str,
    #[case] status: Option<u16>,
) {
    let facts = error.facts();
    assert_eq!(facts.class_name, class_name);
    assert_eq!(facts.status_code, status);
    assert_eq!(facts.message.as_deref(), Some(error.to_string().as_str()));
}

// The legacy success hook fires for the caller's own span, with the handler name as the route
#[tokio::test]
async fn a_successful_route_emits_the_management_span_for_the_callers_parent() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let spans = fixture.tracing().sent();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].hook, SpanHook::Success);
    assert_eq!(spans[0].route, "get_mcp_server_submissions");
    assert_eq!(
        spans[0].parent,
        Some(fixture.tracing().parent().context.clone())
    );
}

// A refused route takes the failure hook, with LiteLLM's exception class and status
#[tokio::test]
async fn a_refused_route_emits_the_management_failure_span_for_the_callers_parent() {
    let fixture = Fixture::new();
    let reply = call(
        fixture.router(),
        get(SUBMISSIONS_PATH, Some(&context(INTERNAL_KEY))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    let spans = fixture.tracing().sent();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].hook, SpanHook::Failure);
    let exception = spans[0].exception.as_ref().unwrap();
    assert_eq!(exception.class_name, "HTTPException");
    assert_eq!(exception.status_code, Some(403));
    assert_eq!(
        spans[0].parent,
        Some(fixture.tracing().parent().context.clone())
    );
}

#[tokio::test]
async fn otel_v2_mode_skips_the_legacy_management_span() {
    let fixture = Fixture::new().with_otel_v2();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(fixture.tracing().sent().is_empty());
}

#[tokio::test]
async fn a_caller_without_a_parent_span_emits_no_management_span() {
    let fixture = Fixture::new().without_caller_span();
    let reply = call(fixture.router(), get(SUBMISSIONS_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(fixture.tracing().sent().is_empty());
}
