use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_models::key_digest::hashing::hash_token;

use crate::jwt_mapping_api::fixtures::rows::mapping_row;
use crate::jwt_mapping_api::fixtures::scripted::ScriptedStore;
use crate::jwt_mapping_api::service::{
    DATABASE_MISSING, UPDATE_FAILED, create_mapping, update_mapping,
};
use crate::jwt_mapping_api::token_hash::{
    AT_MOST_ONE_IDENTIFIER, EXACTLY_ONE_IDENTIFIER, TOKEN_HASH_DETAIL,
};

use super::support::{admin, create_request, state_for, update_request};

#[tokio::test]
async fn update_unset_vs_null() {
    let mut row = mapping_row("m1", "sub", "user-1");
    row.description = Some("before".to_owned());
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let state = state_for(Some(store.clone()), None);
    let response = update_mapping(&state, &admin(), &update_request("m1"))
        .await
        .expect("the empty patch succeeds");
    assert_eq!(response.description.as_deref(), Some("before"));
    assert_eq!(response.jwt_issuer, None);
    assert_eq!(
        store.rows()[0].updated_by.as_deref(),
        Some("default_user_id")
    );

    let mut request = update_request("m1");
    request.description = Some(None);
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the explicit null clears the description");
    assert_eq!(response.description, None);

    let mut request = update_request("m1");
    request.jwt_issuer = Some(Some(String::new()));
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the empty issuer is stored as the global scope");
    assert_eq!(response.jwt_issuer, None);
    assert_eq!(store.rows()[0].jwt_issuer, "");

    let mut request = update_request("m1");
    request.is_active = Some(None);
    let failure = update_mapping(&state, &admin(), &request)
        .await
        .expect_err("a null is_active reaches the not-null column");
    assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure.detail, UPDATE_FAILED);
    assert!(store.rows()[0].is_active);
}

#[tokio::test]
async fn identifier_rules() {
    let store = Arc::new(ScriptedStore::new());
    let state = state_for(Some(store), None);
    let mut request = create_request("sub", "u1");
    request.key = Some("sk-a".to_owned());
    request.token = Some("a".repeat(64));
    let failure = create_mapping(&state, &admin(), &request)
        .await
        .expect_err("both identifiers are refused");
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(failure.detail, EXACTLY_ONE_IDENTIFIER);

    let failure = create_mapping(&state, &admin(), &create_request("sub", "u1"))
        .await
        .expect_err("no identifier is refused");
    assert_eq!(failure.detail, EXACTLY_ONE_IDENTIFIER);

    let mut request = create_request("sub", "u1");
    request.token = Some("A".repeat(64));
    let failure = create_mapping(&state, &admin(), &request)
        .await
        .expect_err("an uppercase hash is refused");
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(failure.detail, TOKEN_HASH_DETAIL);

    let mut request = create_request("sub", "u1");
    request.token = Some("a".repeat(63));
    let failure = create_mapping(&state, &admin(), &request)
        .await
        .expect_err("a short hash is refused");
    assert_eq!(failure.detail, TOKEN_HASH_DETAIL);

    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let state = state_for(Some(store.clone()), None);
    let mut request = update_request("m1");
    request.key = Some("sk-a".to_owned());
    request.token = Some("a".repeat(64));
    let failure = update_mapping(&state, &admin(), &request)
        .await
        .expect_err("both identifiers are refused");
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(failure.detail, AT_MOST_ONE_IDENTIFIER);
    assert!(store.events().is_empty());

    let mut request = update_request("m1");
    request.token = Some("g".repeat(64));
    let failure = update_mapping(&state, &admin(), &request)
        .await
        .expect_err("a non-hex hash is refused");
    assert_eq!(failure.detail, TOKEN_HASH_DETAIL);

    let mut request = update_request("m1");
    request.key = Some("sk-new".to_owned());
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("a plaintext key is hashed once");
    assert_eq!(response.id, "m1");
    assert_eq!(store.rows()[0].token, hash_token("sk-new"));

    let no_database = state_for(None, None);
    let mut request = create_request("sub", "u1");
    request.key = Some("sk-a".to_owned());
    request.token = Some("a".repeat(64));
    let failure = create_mapping(&no_database, &admin(), &request)
        .await
        .expect_err("the database check precedes the identifier check");
    assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure.detail, DATABASE_MISSING);
}
