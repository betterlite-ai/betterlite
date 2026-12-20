use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::jwt_mapping_api::fixtures::rows::{caller, context_for, mapping_row};
use crate::jwt_mapping_api::fixtures::scripted::ScriptedStore;
use crate::jwt_mapping_api::http::{CREATE_PATH, DELETE_PATH, INFO_PATH, LIST_PATH, UPDATE_PATH};
use crate::jwt_mapping_api::service::{CREATE_FORBIDDEN, DATABASE_MISSING, MAPPING_NOT_FOUND};

use super::support::{admin_context, ask, field, fields, int_field, text_field};

#[tokio::test]
async fn http_routes_return_redacted_json() {
    let store = Arc::new(ScriptedStore::new());
    let context = admin_context();
    let body = r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-1", "key": "sk-plaintext", "jwt_issuer": "https://issuer.example", "description": "a mapping"}"#;
    let (created_status, created) = ask(
        Some(Arc::clone(&store)),
        &context,
        "POST",
        CREATE_PATH,
        body,
    )
    .await;
    assert_eq!(created_status, StatusCode::OK);
    assert_eq!(fields(&created).len(), 10);
    assert!(!fields(&created).contains_key("token"));
    assert!(!fields(&created).contains_key("token_hash"));
    assert_eq!(text_field(&created, "jwt_claim_name"), "sub");
    assert_eq!(text_field(&created, "jwt_issuer"), "https://issuer.example");
    assert_eq!(text_field(&created, "description"), "a mapping");
    assert_eq!(text_field(&created, "created_by"), "default_user_id");

    let (listed_status, listed) = ask(
        Some(store),
        &context,
        "GET",
        &format!("{LIST_PATH}?page=1&size=50"),
        "",
    )
    .await;
    assert_eq!(listed_status, StatusCode::OK);
    assert_eq!(int_field(&listed, "total_count"), 1);
    assert_eq!(int_field(&listed, "current_page"), 1);
    assert_eq!(int_field(&listed, "total_pages"), 1);
    let Json::List(mappings) = field(&listed, "mappings") else {
        panic!("the mappings are a list")
    };
    assert_eq!(mappings.len(), 1);
    assert!(!fields(&mappings[0]).contains_key("token"));
}

#[tokio::test]
async fn http_routes_read_and_update() {
    let store = Arc::new(ScriptedStore::new());
    let context = admin_context();
    let body = r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-1", "key": "sk-plaintext"}"#;
    let (created_status, created) = ask(
        Some(Arc::clone(&store)),
        &context,
        "POST",
        CREATE_PATH,
        body,
    )
    .await;
    assert_eq!(created_status, StatusCode::OK);
    let id = text_field(&created, "id").to_owned();

    let (info_status, info) = ask(
        Some(Arc::clone(&store)),
        &context,
        "GET",
        &format!("{INFO_PATH}?id={id}"),
        "",
    )
    .await;
    assert_eq!(info_status, StatusCode::OK);
    assert_eq!(text_field(&info, "id"), id);

    let (updated_status, updated) = ask(
        Some(store),
        &context,
        "POST",
        UPDATE_PATH,
        &format!(r#"{{"id": "{id}", "description": "changed"}}"#),
    )
    .await;
    assert_eq!(updated_status, StatusCode::OK);
    assert_eq!(text_field(&updated, "description"), "changed");
    assert_eq!(text_field(&updated, "updated_by"), "default_user_id");
}

#[tokio::test]
async fn http_routes_delete() {
    let store = Arc::new(ScriptedStore::new());
    let context = admin_context();
    let body = r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-1", "key": "sk-plaintext"}"#;
    let (created_status, created) = ask(
        Some(Arc::clone(&store)),
        &context,
        "POST",
        CREATE_PATH,
        body,
    )
    .await;
    assert_eq!(created_status, StatusCode::OK);
    let id = text_field(&created, "id").to_owned();
    let (deleted_status, deleted) = ask(
        Some(store),
        &context,
        "POST",
        DELETE_PATH,
        &format!(r#"{{"id": "{id}"}}"#),
    )
    .await;
    assert_eq!(deleted_status, StatusCode::OK);
    assert_eq!(text_field(&deleted, "status"), "success");
}

#[rstest]
#[case::page_zero("page=0")]
#[case::size_zero("size=0")]
#[case::size_over_the_maximum("size=101")]
#[case::page_not_an_integer("page=abc")]
#[tokio::test]
async fn list_rejects_out_of_range_pagination(#[case] query: &str) {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let uri = format!("{LIST_PATH}?{query}");
    let (status, _) = ask(Some(store), &admin_context(), "GET", &uri, "").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
}

#[tokio::test]
async fn list_accepts_size_at_the_maximum() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let uri = format!("{LIST_PATH}?page=1&size=100");
    let (status, listed) = ask(Some(store), &admin_context(), "GET", &uri, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(int_field(&listed, "total_count"), 1);
}

#[tokio::test]
async fn list_keeps_the_last_repeated_page() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let uri = format!("{LIST_PATH}?page=0&page=1&size=50");
    let (status, listed) = ask(Some(store), &admin_context(), "GET", &uri, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(int_field(&listed, "current_page"), 1);
}

#[tokio::test]
async fn list_rejects_a_repeated_page_ending_in_zero() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let uri = format!("{LIST_PATH}?page=1&page=0");
    let (status, _) = ask(Some(store), &admin_context(), "GET", &uri, "").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn info_keeps_the_last_repeated_id() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let uri = format!("{INFO_PATH}?id=missing&id=m1");
    let (status, info) = ask(Some(store), &admin_context(), "GET", &uri, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_field(&info, "id"), "m1");
}

#[tokio::test]
async fn http_validation_and_permission_errors() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let context = admin_context();
    let (missing_info_status, _) =
        ask(Some(Arc::clone(&store)), &context, "GET", INFO_PATH, "").await;
    assert_eq!(missing_info_status, StatusCode::UNPROCESSABLE_ENTITY);
    let (forbidden_status, forbidden_body) = ask(
        Some(Arc::clone(&store)),
        &context_for(
            &caller("ordinary", UserRole::InternalUser).expect("the ordinary caller"),
            "ordinary",
        ),
        "POST",
        CREATE_PATH,
        r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-2", "key": "sk-ordinary"}"#,
    )
    .await;
    assert_eq!(forbidden_status, StatusCode::FORBIDDEN);
    assert_eq!(text_field(&forbidden_body, "detail"), CREATE_FORBIDDEN);
    let (missing_database_status, missing_database_body) =
        ask(None, &context, "POST", DELETE_PATH, r#"{"id": "m1"}"#).await;
    assert_eq!(missing_database_status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_field(&missing_database_body, "detail"),
        DATABASE_MISSING
    );
    let (missing_row_status, missing_row_body) = ask(
        Some(store),
        &context,
        "POST",
        UPDATE_PATH,
        r#"{"id": "missing", "description": "x"}"#,
    )
    .await;
    assert_eq!(missing_row_status, StatusCode::NOT_FOUND);
    assert_eq!(text_field(&missing_row_body, "detail"), MAPPING_NOT_FOUND);
}
