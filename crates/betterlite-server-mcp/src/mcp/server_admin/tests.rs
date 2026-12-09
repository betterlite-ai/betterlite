#![cfg(test)]

pub(crate) mod support;

use std::collections::BTreeMap;

use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_stored_contracts::pinned::PinnedError;
use betterlite_mcp::registry::resolution::ResolveError;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::PayloadError;
use rstest::rstest;
use serde::Deserialize;

use crate::mcp::admin_credential_view::CredentialViewError;
use crate::mcp::server_writes::ServerWriteError;
use crate::proxy_config_state::error::ConfigStateError;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;

use super::error::Issue;
use super::{
    AdminError, CREATE_FORBIDDEN, CREATE_PATH, DELETE_FORBIDDEN, IMPORT_FORBIDDEN, IMPORT_PATH,
    MAKE_PUBLIC_PATH, UPDATE_FORBIDDEN, routes,
};
use support::{
    CREATE_BODY, Fixture, IMPORT_PATH as IMPORT_URI, SERVER_ONE_PATH, UPDATE_BODY, UPDATE_PATH,
    admin, call, delete, get, post, put, send, viewer,
};

const EMPTY_IMPORT: &str = r#"{"mcp_servers":[]}"#;
const EMPTY_IDS: &str = r#"{"mcp_server_ids":[]}"#;
const VIEWER_ROLE_TEXT: &str =
    "Only proxy admins can update public mcp servers. Your role=proxy_admin_viewer";

async fn respond(error: AdminError) -> (StatusCode, Vec<u8>) {
    let response = error.into_response();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, body.to_vec())
}

#[derive(Deserialize)]
struct ObjectDetail {
    detail: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct TextDetail {
    detail: String,
}

#[derive(Deserialize)]
struct IssueList {
    detail: Vec<IssueEnvelope>,
}

#[derive(Deserialize)]
struct IssueEnvelope {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

#[derive(Deserialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Deserialize)]
struct InternalMessage {
    message: String,
    #[serde(rename = "type")]
    kind: String,
}

fn separator_error() -> PayloadError {
    PayloadError::SeparatorInName {
        separator: String::from("-"),
        name: String::from("bad-name"),
    }
}

fn mutation_error() -> MutationError {
    MutationError::Rows(Box::new(McpTableError::MissingServerId))
}

#[tokio::test]
async fn routes_register_the_five_write_endpoints() {
    let fixture = Fixture::new();
    let created = call(
        fixture.router(),
        post(CREATE_PATH, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let updated = call(
        fixture.router(),
        put(UPDATE_PATH, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(updated.status(), StatusCode::ACCEPTED);
    let imported = call(
        fixture.router(),
        post(IMPORT_PATH, Some(&admin()), EMPTY_IMPORT),
    )
    .await;
    assert_eq!(imported.status(), StatusCode::OK);
    let deleted = call(fixture.router(), delete(SERVER_ONE_PATH, Some(&admin()))).await;
    assert_eq!(deleted.status(), StatusCode::ACCEPTED);
    let published = call(
        fixture.router(),
        post(MAKE_PUBLIC_PATH, Some(&admin()), EMPTY_IDS),
    )
    .await;
    assert_eq!(published.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn routes_reject_a_method_each_path_does_not_serve() {
    let fixture = Fixture::new();
    let create_get = call(fixture.router(), get(CREATE_PATH, Some(&admin()))).await;
    assert_eq!(create_get.status(), StatusCode::METHOD_NOT_ALLOWED);
    let import_put = call(
        fixture.router(),
        put(IMPORT_URI, Some(&admin()), EMPTY_IMPORT),
    )
    .await;
    assert_eq!(import_put.status(), StatusCode::METHOD_NOT_ALLOWED);
    let public_get = call(fixture.router(), get(MAKE_PUBLIC_PATH, Some(&admin()))).await;
    assert_eq!(public_get.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[rstest]
#[case::create("POST", CREATE_PATH, CREATE_BODY, CREATE_FORBIDDEN)]
#[case::import("POST", IMPORT_PATH, EMPTY_IMPORT, IMPORT_FORBIDDEN)]
#[case::update("PUT", UPDATE_PATH, UPDATE_BODY, UPDATE_FORBIDDEN)]
#[case::delete("DELETE", SERVER_ONE_PATH, "", DELETE_FORBIDDEN)]
#[case::make_public("POST", MAKE_PUBLIC_PATH, EMPTY_IDS, VIEWER_ROLE_TEXT)]
#[tokio::test]
async fn every_route_refuses_a_view_only_admin(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let caller = viewer();
    let request = send(method, path, Some(&caller), body);
    let reply = call(Fixture::new().router(), request).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(&reply.detail()["error"], expected);
}

#[rstest]
#[case::create("POST", CREATE_PATH, CREATE_BODY, CREATE_FORBIDDEN)]
#[case::import("POST", IMPORT_PATH, EMPTY_IMPORT, IMPORT_FORBIDDEN)]
#[case::update("PUT", UPDATE_PATH, UPDATE_BODY, UPDATE_FORBIDDEN)]
#[case::delete("DELETE", SERVER_ONE_PATH, "", DELETE_FORBIDDEN)]
#[case::make_public(
    "POST",
    MAKE_PUBLIC_PATH,
    EMPTY_IDS,
    "Only proxy admins can update public mcp servers. Your role=None"
)]
#[tokio::test]
async fn every_route_refuses_a_request_without_a_key(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let request = send(method, path, None, body);
    let reply = call(Fixture::new().router(), request).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(&reply.detail()["error"], expected);
}

#[tokio::test]
async fn object_details_wrap_the_error_text() {
    let (status, body) = respond(AdminError::Database(ProxyCheckError::Database {
        message: String::from("Database not connected"),
    }))
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: ObjectDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(&parsed.detail["error"], "Database not connected");
    let (failed_status, failed_body) = respond(AdminError::CreateFailed {
        source: ServerWriteError::MissingServerId,
    })
    .await;
    assert_eq!(failed_status, StatusCode::INTERNAL_SERVER_ERROR);
    let failed_parsed: ObjectDetail = serde_json::from_slice(&failed_body).unwrap();
    assert_eq!(
        &failed_parsed.detail["error"],
        "Error creating mcp server: the MCP server update has no server_id"
    );
}

#[tokio::test]
async fn string_details_stay_plain_strings() {
    let (status, body) = respond(AdminError::PublicNotFound {
        server_id: String::from("test-missing"),
    })
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let parsed: TextDetail = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.detail, "MCP Server with ID test-missing not found");
    let (failed_status, failed_body) = respond(AdminError::PublicFailed {
        message: String::from("boom"),
    })
    .await;
    assert_eq!(failed_status, StatusCode::INTERNAL_SERVER_ERROR);
    let failed_parsed: TextDetail = serde_json::from_slice(&failed_body).unwrap();
    assert_eq!(failed_parsed.detail, "boom");
    let (store_status, store_body) = respond(AdminError::PublicStoreFailed {
        source: ConfigStateError::InvalidStoredSection { section: "global" },
    })
    .await;
    assert_eq!(store_status, StatusCode::INTERNAL_SERVER_ERROR);
    let store_parsed: TextDetail = serde_json::from_slice(&store_body).unwrap();
    assert_eq!(
        store_parsed.detail,
        "the stored global config row is not a JSON object"
    );
}

#[tokio::test]
async fn invalid_body_details_carry_the_issue_list() {
    let issue = Issue {
        kind: "value_error",
        loc: vec![String::from("body")],
        msg: String::from("a problem"),
    };
    let (status, body) = respond(AdminError::InvalidBody {
        issues: vec![issue],
    })
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let parsed: IssueList = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.detail[0].kind, "value_error");
    assert_eq!(parsed.detail[0].loc, vec!["body"]);
    assert_eq!(parsed.detail[0].msg, "a problem");
}

#[rstest]
#[case::lookup(AdminError::Lookup(McpTableError::MissingServerId))]
#[case::resolve(AdminError::Resolve(ResolveError::from(McpTableError::MissingServerId)))]
#[case::write(AdminError::Write(ServerWriteError::MissingServerId))]
#[case::registry(AdminError::Registry(mutation_error()))]
#[case::redaction(AdminError::Redaction(CredentialViewError::Pinned(
    PinnedError::InvalidToolRecord
)))]
#[case::default_auth(AdminError::DefaultAuth(AuthError::NonStringApiKey))]
#[tokio::test]
async fn internal_errors_render_the_generic_body(#[case] error: AdminError) {
    let (status, body) = respond(error).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: InternalBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.error.message, "Internal server error");
    assert_eq!(parsed.error.kind, "internal_server_error");
}

#[rstest]
#[case::create_forbidden(AdminError::CreateForbidden, StatusCode::FORBIDDEN)]
#[case::import_forbidden(AdminError::ImportForbidden, StatusCode::FORBIDDEN)]
#[case::update_forbidden(AdminError::UpdateForbidden, StatusCode::FORBIDDEN)]
#[case::delete_forbidden(AdminError::DeleteForbidden, StatusCode::FORBIDDEN)]
#[case::public_forbidden(
    AdminError::PublicForbidden {
        role: String::from("None")
    },
    StatusCode::FORBIDDEN
)]
#[case::reserved_id(
    AdminError::ReservedId {
        server_id: String::from("all-team-mcpservers")
    },
    StatusCode::BAD_REQUEST
)]
#[case::already_exists(
    AdminError::AlreadyExists {
        server_id: String::from("test-srv-1")
    },
    StatusCode::BAD_REQUEST
)]
#[case::conflict(
    AdminError::Conflict {
        message: String::from("taken")
    },
    StatusCode::BAD_REQUEST
)]
#[case::discovery(AdminError::DiscoveryNotEligible, StatusCode::BAD_REQUEST)]
#[case::dcr(
    AdminError::DcrNotAllowed {
        stored: String::from("None")
    },
    StatusCode::BAD_REQUEST
)]
#[case::not_found_update(
    AdminError::NotFoundUpdate {
        server_id: String::from("test-srv-1")
    },
    StatusCode::NOT_FOUND
)]
#[case::not_found_delete(
    AdminError::NotFoundDelete {
        server_id: String::from("test-srv-1")
    },
    StatusCode::NOT_FOUND
)]
#[case::public_not_found(
    AdminError::PublicNotFound {
        server_id: String::from("test-srv-1")
    },
    StatusCode::NOT_FOUND
)]
fn gate_and_not_found_failures_keep_their_status(
    #[case] error: AdminError,
    #[case] expected: StatusCode,
) {
    assert_eq!(error.status(), expected);
}

#[rstest]
#[case::separator(AdminError::Payload(separator_error()), StatusCode::BAD_REQUEST)]
#[case::unknown_required(
    AdminError::Payload(PayloadError::UnknownRequiredFields {
        unknown: String::from("x")
    }),
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::missing_required(
    AdminError::Payload(PayloadError::MissingRequiredFields {
        missing: String::from("x")
    }),
    StatusCode::BAD_REQUEST
)]
#[case::create_failed(
    AdminError::CreateFailed {
        source: ServerWriteError::MissingServerId
    },
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::public_failed(
    AdminError::PublicFailed {
        message: String::from("boom")
    },
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::public_store_failed(
    AdminError::PublicStoreFailed {
        source: ConfigStateError::InvalidStoredSection { section: "global" }
    },
    StatusCode::INTERNAL_SERVER_ERROR
)]
fn payload_and_write_failures_keep_their_status(
    #[case] error: AdminError,
    #[case] expected: StatusCode,
) {
    assert_eq!(error.status(), expected);
}

#[tokio::test]
async fn failure_facts_name_the_exception_like_litellm() {
    let forbidden = AdminError::CreateForbidden.facts();
    assert_eq!(forbidden.class_name, "HTTPException");
    assert_eq!(forbidden.status_code, Some(403));
    let validation = AdminError::InvalidBody { issues: Vec::new() }.facts();
    assert_eq!(validation.class_name, "RequestValidationError");
    assert_eq!(validation.status_code, Some(422));
    let internal = AdminError::Write(ServerWriteError::MissingServerId).facts();
    assert_eq!(internal.class_name, "Exception");
    assert_eq!(internal.status_code, None);
}

#[tokio::test]
async fn the_state_is_built_with_every_port() {
    let fixture = Fixture::new();
    let state = fixture.state();
    assert!(state.database.is_some());
    assert!(fixture.journal().is_empty());
    let _router = routes(state);
}
