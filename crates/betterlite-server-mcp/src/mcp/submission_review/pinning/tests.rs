#![cfg(test)]

use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use rstest::rstest;
use serde::Deserialize;

use super::super::tests::support::{
    ADMIN_KEY, BASE_ROW, Fixture, INTERNAL_KEY, NO_ROLE_KEY, NO_USER_ADMIN_KEY, REGISTRY_SERVER,
    VIEWER_KEY, admin, call, context, delete, error_text, pinned_tools, post, post_with_header,
    viewer,
};
use super::{PIN_PATH, UNPIN_PATH};

const PIN_FORBIDDEN: &str = "Admin access required to pin MCP server tools.";
const UNPIN_FORBIDDEN: &str = "Admin access required to unpin MCP server tools.";
const NOT_FOUND: &str = "MCP server 'test-srv-1' not found in the database.";
const EMPTY_CATALOG: &str =
    "MCP server 'test-srv-1' exposes no tools that pass the guardrails; nothing to pin.";
const CATALOG: &str = r#"{"weather.current":{"description":"Get the current weather","input_schema":{"type":"object"}},"weather.forecast":{"description":"","input_schema":{}}}"#;

#[derive(Deserialize)]
struct UnpinReply {
    server_id: String,
    status: String,
}

#[rstest]
#[case(ADMIN_KEY, StatusCode::NOT_FOUND)]
#[case(VIEWER_KEY, StatusCode::FORBIDDEN)]
#[case(INTERNAL_KEY, StatusCode::FORBIDDEN)]
#[case(NO_ROLE_KEY, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn pin_admits_only_proxy_admins(#[case] key: &str, #[case] expected: StatusCode) {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    let reply = call(fixture.router(), post(PIN_PATH, Some(&context(key)), "")).await;
    assert_eq!(reply.status(), expected);
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(error_text(&reply), PIN_FORBIDDEN);
    } else {
        assert_eq!(error_text(&reply), NOT_FOUND);
    }
}

#[rstest]
#[case(ADMIN_KEY, StatusCode::NOT_FOUND)]
#[case(VIEWER_KEY, StatusCode::FORBIDDEN)]
#[case(INTERNAL_KEY, StatusCode::FORBIDDEN)]
#[case(NO_ROLE_KEY, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn unpin_admits_only_proxy_admins(#[case] key: &str, #[case] expected: StatusCode) {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), delete(UNPIN_PATH, Some(&context(key)))).await;
    assert_eq!(reply.status(), expected);
    if expected == StatusCode::FORBIDDEN {
        assert_eq!(error_text(&reply), UNPIN_FORBIDDEN);
    } else {
        assert_eq!(error_text(&reply), NOT_FOUND);
    }
}

#[tokio::test]
async fn pin_answers_404_when_the_row_is_missing() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_text(&reply), NOT_FOUND);
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("registry.server_by_id:test-srv-1"),
        ]
    );
}

#[tokio::test]
async fn pin_answers_404_when_the_registry_record_is_missing() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_text(&reply), NOT_FOUND);
    assert_eq!(fixture.catalog().calls().len(), 0);
}

#[tokio::test]
async fn pin_answers_400_when_the_catalog_is_empty() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_text(&reply), EMPTY_CATALOG);
    assert!(fixture.store().pinned_calls().is_empty());
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn pin_stores_the_catalog_and_refreshes_the_registry_in_order() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    let tools = pinned_tools(CATALOG);
    fixture.catalog().returns(tools.clone());
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: BTreeMap<String, PinnedMCPTool> = reply.json();
    assert_eq!(body, tools);
    let calls = fixture.store().pinned_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_id, "test-srv-1");
    assert_eq!(calls[0].touched_by, "test-admin");
    assert_eq!(calls[0].tools, Some(tools));
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("registry.server_by_id:test-srv-1"),
            String::from("catalog.fetch_pinnable:test-srv-1"),
            String::from("store.set_mcp_server_pinned_tools:test-srv-1"),
            String::from("registry.update:test-srv-1"),
            String::from("registry.reload"),
        ]
    );
}

#[tokio::test]
async fn pin_passes_the_registry_record_the_key_and_the_request_to_the_fetcher() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    let reply = call(
        fixture.router(),
        post_with_header(PIN_PATH, Some(&admin()), "", "x-test-header", "forwarded"),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let calls = fixture.catalog().calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_id, "test-srv-1");
    assert_eq!(calls[0].user_id.as_deref(), Some("test-admin"));
    assert_eq!(calls[0].forwarded_header.as_deref(), Some("forwarded"));
}

#[tokio::test]
async fn pin_uses_the_admin_name_when_the_key_has_no_user_id() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    let reply = call(
        fixture.router(),
        post(PIN_PATH, Some(&context(NO_USER_ADMIN_KEY)), ""),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        fixture.store().pinned_calls()[0].touched_by,
        "default_user_id"
    );
}

#[tokio::test]
async fn pin_answers_404_when_the_write_finds_no_row() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    fixture.store().pinned_missing();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_text(&reply), NOT_FOUND);
    assert!(
        !fixture
            .journal()
            .iter()
            .any(|entry| entry.starts_with("registry.update"))
    );
}

#[tokio::test]
async fn pin_answers_the_generic_500_when_the_write_fails() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    fixture.store().fail_pinned();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().kind, "internal_server_error");
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("registry.server_by_id:test-srv-1"),
            String::from("catalog.fetch_pinnable:test-srv-1"),
            String::from("store.set_mcp_server_pinned_tools:test-srv-1"),
        ]
    );
}

#[tokio::test]
async fn pin_answers_the_generic_500_when_the_registry_update_fails() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    fixture.mutator().fail_update();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = reply.error();
    assert_eq!(body.message, "Internal server error");
    assert_eq!(body.kind, "internal_server_error");
    assert!(!fixture.journal().contains(&String::from("registry.reload")));
}

#[tokio::test]
async fn pin_answers_the_generic_500_when_the_reload_fails() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    fixture.mutator().fail_reload();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let journal = fixture.journal();
    assert!(journal.contains(&String::from("registry.update:test-srv-1")));
    assert!(journal.contains(&String::from("registry.reload")));
}

// the reload reads the database, so its outage reaches the unhandled handler's 503
#[tokio::test]
async fn pin_answers_a_registry_outage_with_no_db_connection() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().returns(pinned_tools(CATALOG));
    fixture.mutator().fail_reload_with_outage();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = reply.error();
    assert_eq!(body.kind, "no_db_connection");
    assert_eq!(body.param.as_deref(), Some("None"));
    assert_eq!(body.code.as_deref(), Some("503"));
}

#[tokio::test]
async fn pin_relays_an_upstream_http_exception() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture
        .catalog()
        .fails_with_exception(StatusCode::BAD_GATEWAY, "upstream unreachable");
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(error_text(&reply), "upstream unreachable");
    assert!(fixture.store().pinned_calls().is_empty());
}

#[tokio::test]
async fn pin_answers_the_generic_500_when_the_fetch_fails() {
    let fixture = Fixture::new().with_registry_server(REGISTRY_SERVER);
    fixture.store().seed(BASE_ROW);
    fixture.view().seed(REGISTRY_SERVER);
    fixture.catalog().fails();
    let reply = call(fixture.router(), post(PIN_PATH, Some(&admin()), "")).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.error().kind, "internal_server_error");
}

#[tokio::test]
async fn unpin_stores_no_pin_and_refreshes_the_registry_in_order() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    let reply = call(fixture.router(), delete(UNPIN_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let body: UnpinReply = reply.json();
    assert_eq!(body.server_id, "test-srv-1");
    assert_eq!(body.status, "unpinned");
    let calls = fixture.store().pinned_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_id, "test-srv-1");
    assert!(calls[0].tools.is_none());
    assert_eq!(calls[0].touched_by, "test-admin");
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.get_mcp_server:test-srv-1"),
            String::from("store.set_mcp_server_pinned_tools:test-srv-1"),
            String::from("registry.update:test-srv-1"),
            String::from("registry.reload"),
        ]
    );
}

#[tokio::test]
async fn unpin_answers_404_when_the_row_is_missing() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), delete(UNPIN_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_text(&reply), NOT_FOUND);
    assert!(fixture.store().pinned_calls().is_empty());
}

#[tokio::test]
async fn unpin_answers_404_when_the_write_finds_no_row() {
    let fixture = Fixture::new();
    fixture.store().seed(BASE_ROW);
    fixture.store().pinned_missing();
    let reply = call(fixture.router(), delete(UNPIN_PATH, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_text(&reply), NOT_FOUND);
    assert!(
        !fixture
            .journal()
            .iter()
            .any(|entry| entry.starts_with("registry.update"))
    );
}

#[tokio::test]
async fn pin_and_unpin_refuse_a_non_admin_before_the_database_check() {
    let fixture = Fixture::new().without_database();
    let pinned = call(fixture.router(), post(PIN_PATH, Some(&viewer()), "")).await;
    assert_eq!(pinned.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&pinned), PIN_FORBIDDEN);
    let unpinned = call(fixture.router(), delete(UNPIN_PATH, Some(&viewer()))).await;
    assert_eq!(unpinned.status(), StatusCode::FORBIDDEN);
    assert_eq!(error_text(&unpinned), UNPIN_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}
