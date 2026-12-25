#![cfg(test)]

use axum::http::StatusCode;
use betterlite_config::sections::mcp_toolset_storage::{MCPToolsetStorageError, MCPToolsetTool};
use betterlite_db::auxiliary_repository::repository::TableError;

use betterlite_server_base::json_body::decode_body;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

use super::error::{
    CREATE_FORBIDDEN, DELETE_FORBIDDEN, DETAIL_FORBIDDEN, NO_SELECTORS, RouteError,
    TERMINATE_FORBIDDEN, UPDATE_FORBIDDEN, VIEW_FORBIDDEN,
};

mod corpus;
mod session;
mod spans;
pub(crate) mod support;
mod timeout;
mod toolset;

fn assert_facts(error: &RouteError, class_name: &str, status: Option<u16>, message: &str) {
    let facts = error.facts();
    assert_eq!(facts.class_name, class_name);
    assert_eq!(facts.status_code, status);
    assert_eq!(facts.response_status_code, status);
    assert_eq!(facts.message.as_deref(), Some(message));
}

#[test]
fn route_error_facts_name_the_litellm_exception() {
    assert_facts(
        &RouteError::InvalidQuery { issues: Vec::new() },
        "RequestValidationError",
        Some(422),
        "the query parameters failed FastAPI request validation",
    );
    let body = decode_body::<MCPToolsetTool>(b"").unwrap_err();
    assert_facts(
        &RouteError::Body(body),
        "RequestValidationError",
        Some(422),
        "Field required",
    );
    assert_facts(
        &RouteError::Database(ProxyCheckError::Database {
            message: String::from("Database not connected. Connect a database to your proxy"),
        }),
        "HTTPException",
        Some(500),
        "Database not connected. Connect a database to your proxy",
    );
}

#[test]
fn forbidden_errors_are_http_exceptions() {
    assert_facts(
        &RouteError::CreateForbidden,
        "HTTPException",
        Some(403),
        CREATE_FORBIDDEN,
    );
    assert_facts(
        &RouteError::UpdateForbidden,
        "HTTPException",
        Some(403),
        UPDATE_FORBIDDEN,
    );
    assert_facts(
        &RouteError::DeleteForbidden,
        "HTTPException",
        Some(403),
        DELETE_FORBIDDEN,
    );
    assert_facts(
        &RouteError::DetailForbidden,
        "HTTPException",
        Some(403),
        DETAIL_FORBIDDEN,
    );
    assert_facts(
        &RouteError::ViewForbidden,
        "HTTPException",
        Some(403),
        VIEW_FORBIDDEN,
    );
    assert_facts(
        &RouteError::TerminateForbidden,
        "HTTPException",
        Some(403),
        TERMINATE_FORBIDDEN,
    );
}

#[test]
fn conflict_not_found_and_store_errors() {
    assert_facts(
        &RouteError::NoSelectors,
        "HTTPException",
        Some(400),
        NO_SELECTORS,
    );
    assert_facts(
        &RouteError::Duplicate {
            message: String::from("A toolset with that name already exists."),
        },
        "HTTPException",
        Some(409),
        "A toolset with that name already exists.",
    );
    assert_facts(
        &RouteError::NotFound {
            toolset_id: String::from("test-toolset-1"),
        },
        "HTTPException",
        Some(404),
        "Toolset 'test-toolset-1' not found.",
    );
    assert_facts(
        &RouteError::Store(MCPToolsetStorageError::Table(TableError::MissingRow)),
        "Exception",
        None,
        "the toolset store failed",
    );
}

#[test]
fn database_unavailable_store_failures_are_503() {
    let pool = RouteError::Store(support::pool_unavailable_error());
    assert_eq!(pool.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_facts(&pool, "Exception", Some(503), "the toolset store failed");
    let transport = RouteError::Store(support::transport_unavailable_error());
    assert_eq!(transport.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_facts(
        &transport,
        "Exception",
        Some(503),
        "the toolset store failed",
    );
}
