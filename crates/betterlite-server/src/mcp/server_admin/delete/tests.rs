#![cfg(test)]

use axum::http::StatusCode;

use super::super::tests::support::{
    DeleteBehavior, Fixture, SERVER_ONE_PATH, admin, call, delete, viewer,
};
use super::super::{DATABASE_WITH_DOCS_MESSAGE, DELETE_FORBIDDEN};

#[tokio::test]
async fn delete_answers_202_with_an_empty_body() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(reply.is_empty());
    assert!(reply.content_type().is_none());
    assert_eq!(
        fixture.journal(),
        vec![
            "store.delete:test-srv-1",
            "registry.remove:test-srv-1",
            "registry.reload",
        ]
    );
}

#[tokio::test]
async fn delete_requires_a_database_before_the_gate() {
    let fixture = Fixture::new().without_database();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&viewer()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        DATABASE_WITH_DOCS_MESSAGE
    );
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn delete_refuses_a_view_only_admin() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&viewer()))).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), DELETE_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn delete_refuses_a_request_without_a_key() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, None)).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail().get("error").unwrap(), DELETE_FORBIDDEN);
}

#[tokio::test]
async fn delete_reports_a_missing_server_as_404() {
    let fixture = Fixture::new();
    fixture.store().delete_with(DeleteBehavior::Missing);
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail().get("error").unwrap(),
        "MCP Server not found, passed server_id=test-srv-1"
    );
    assert_eq!(fixture.journal(), vec!["store.delete:test-srv-1"]);
}

#[tokio::test]
async fn delete_store_error_is_a_generic_500() {
    let fixture = Fixture::new();
    fixture.store().delete_with(DeleteBehavior::Fails);
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().message, "Internal server error");
    assert!(
        !fixture
            .journal()
            .contains(&String::from("registry.remove:test-srv-1"))
    );
}

#[tokio::test]
async fn delete_registry_removal_failure_is_500_and_skips_the_reload() {
    let fixture = Fixture::new();
    fixture.mutator().fail_remove();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        fixture.journal(),
        vec!["store.delete:test-srv-1", "registry.remove:test-srv-1"]
    );
}

#[tokio::test]
async fn delete_registry_reload_failure_is_500() {
    let fixture = Fixture::new();
    fixture.mutator().fail_reload();
    let reply = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fixture.journal().contains(&String::from("registry.reload")));
}
