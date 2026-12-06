use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::jwt_mapping_api::fixtures::rows::{caller_context, mapping_row};
use crate::jwt_mapping_api::fixtures::scripted::ScriptedStore;
use crate::jwt_mapping_api::http::{CREATE_PATH, DELETE_PATH, INFO_PATH, LIST_PATH, UPDATE_PATH};
use crate::jwt_mapping_api::service::{CREATE_FORBIDDEN, DATABASE_MISSING, MAPPING_NOT_FOUND};

use super::support::{admin_context, ask, field, fields, int_field, text_field};

#[tokio::test]
async fn http_routes_return_redacted_json() {
    let store = Arc::new(ScriptedStore::new());
    let context = admin_context();
    let body = r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-1", "key": "sk-plaintext", "jwt_issuer": "https://issuer.example", "description": "a mapping"}"#;
    let (status, created) = ask(Some(store.clone()), &context, "POST", CREATE_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fields(&created).len(), 10);
    assert!(!fields(&created).contains_key("token"));
    assert!(!fields(&created).contains_key("token_hash"));
    assert_eq!(text_field(&created, "jwt_claim_name"), "sub");
    assert_eq!(text_field(&created, "jwt_issuer"), "https://issuer.example");
    assert_eq!(text_field(&created, "description"), "a mapping");
    assert_eq!(text_field(&created, "created_by"), "default_user_id");
    let id = text_field(&created, "id").to_owned();

    let (status, listed) = ask(
        Some(store.clone()),
        &context,
        "GET",
        &format!("{LIST_PATH}?page=1&size=50"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(int_field(&listed, "total_count"), 1);
    assert_eq!(int_field(&listed, "current_page"), 1);
    assert_eq!(int_field(&listed, "total_pages"), 1);
    let Json::List(mappings) = field(&listed, "mappings") else {
        panic!("the mappings are a list")
    };
    assert_eq!(mappings.len(), 1);
    assert!(!fields(&mappings[0]).contains_key("token"));

    let (status, info) = ask(
        Some(store.clone()),
        &context,
        "GET",
        &format!("{INFO_PATH}?id={id}"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_field(&info, "id"), id);

    let (status, updated) = ask(
        Some(store.clone()),
        &context,
        "POST",
        UPDATE_PATH,
        &format!(r#"{{"id": "{id}", "description": "changed"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_field(&updated, "description"), "changed");
    assert_eq!(text_field(&updated, "updated_by"), "default_user_id");

    let (status, deleted) = ask(
        Some(store),
        &context,
        "POST",
        DELETE_PATH,
        &format!(r#"{{"id": "{id}"}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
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
async fn http_validation_and_permission_errors() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let context = admin_context();
    let (status, _) = ask(Some(store.clone()), &context, "GET", INFO_PATH, "").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = ask(
        Some(store.clone()),
        &caller_context("ordinary", UserRole::InternalUser),
        "POST",
        CREATE_PATH,
        r#"{"jwt_claim_name": "sub", "jwt_claim_value": "user-2", "key": "sk-ordinary"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(text_field(&body, "detail"), CREATE_FORBIDDEN);
    let (status, body) = ask(None, &context, "POST", DELETE_PATH, r#"{"id": "m1"}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_field(&body, "detail"), DATABASE_MISSING);
    let (status, body) = ask(
        Some(store),
        &context,
        "POST",
        UPDATE_PATH,
        r#"{"id": "missing", "description": "x"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text_field(&body, "detail"), MAPPING_NOT_FOUND);
}
