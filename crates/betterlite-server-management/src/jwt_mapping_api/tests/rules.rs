use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::key_digest::hashing::hash_token;
use secrecy::SecretString;

use crate::jwt_mapping_api::fixtures::rows::mapping_row;
use crate::jwt_mapping_api::fixtures::scripted::ScriptedStore;
use crate::jwt_mapping_api::service::{
    DATABASE_MISSING, UPDATE_FAILED, create_mapping, update_mapping,
};
use crate::jwt_mapping_api::token_hash::{
    AT_MOST_ONE_IDENTIFIER, EXACTLY_ONE_IDENTIFIER, TOKEN_HASH_DETAIL,
};
use crate::jwt_mapping_api::types::{Nullable, update_request as parse_update_request};

use super::support::{admin, create_request, state_for, update_request};

#[tokio::test]
async fn update_unset_vs_null() {
    let mut row = mapping_row("m1", "sub", "user-1");
    row.description = Some("before".to_owned());
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let state = state_for(Some(Arc::clone(&store)), None);
    let response = update_mapping(&state, &admin(), &update_request("m1"))
        .await
        .expect("the empty patch succeeds");
    assert_eq!(response.description.as_deref(), Some("before"));
    assert_eq!(response.jwt_issuer, None);
    assert_eq!(
        store.rows()[0].updated_by.as_deref(),
        Some("default_user_id")
    );

    let mut null_description = update_request("m1");
    null_description.description = Some(Nullable::Null);
    let nulled_response = update_mapping(&state, &admin(), &null_description)
        .await
        .expect("the explicit null clears the description");
    assert_eq!(nulled_response.description, None);

    let mut empty_issuer = update_request("m1");
    empty_issuer.jwt_issuer = Some(Nullable::Value(String::new()));
    let global_response = update_mapping(&state, &admin(), &empty_issuer)
        .await
        .expect("the empty issuer is stored as the global scope");
    assert_eq!(global_response.jwt_issuer, None);
    assert_eq!(store.rows()[0].jwt_issuer, "");

    let mut null_active = update_request("m1");
    null_active.is_active = Some(Nullable::Null);
    let failure = update_mapping(&state, &admin(), &null_active)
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
    let mut both_create = create_request("sub", "u1");
    both_create.key = Some(SecretString::from("sk-a"));
    both_create.token = Some("a".repeat(64));
    let both_create_failure = create_mapping(&state, &admin(), &both_create)
        .await
        .expect_err("both identifiers are refused");
    assert_eq!(both_create_failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(both_create_failure.detail, EXACTLY_ONE_IDENTIFIER);

    let missing_create_failure = create_mapping(&state, &admin(), &create_request("sub", "u1"))
        .await
        .expect_err("no identifier is refused");
    assert_eq!(missing_create_failure.detail, EXACTLY_ONE_IDENTIFIER);

    let mut uppercase_create = create_request("sub", "u1");
    uppercase_create.token = Some("A".repeat(64));
    let uppercase_failure = create_mapping(&state, &admin(), &uppercase_create)
        .await
        .expect_err("an uppercase hash is refused");
    assert_eq!(uppercase_failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(uppercase_failure.detail, TOKEN_HASH_DETAIL);

    let mut short_create = create_request("sub", "u1");
    short_create.token = Some("a".repeat(63));
    let short_failure = create_mapping(&state, &admin(), &short_create)
        .await
        .expect_err("a short hash is refused");
    assert_eq!(short_failure.detail, TOKEN_HASH_DETAIL);
}

#[tokio::test]
async fn update_identifier_rules() {
    let update_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let update_state = state_for(Some(Arc::clone(&update_store)), None);
    let mut both_update = update_request("m1");
    both_update.key = Some(SecretString::from("sk-a"));
    both_update.token = Some("a".repeat(64));
    let both_update_failure = update_mapping(&update_state, &admin(), &both_update)
        .await
        .expect_err("both identifiers are refused");
    assert_eq!(both_update_failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(both_update_failure.detail, AT_MOST_ONE_IDENTIFIER);
    assert!(update_store.events().is_empty());

    let mut non_hex_update = update_request("m1");
    non_hex_update.token = Some("g".repeat(64));
    let non_hex_failure = update_mapping(&update_state, &admin(), &non_hex_update)
        .await
        .expect_err("a non-hex hash is refused");
    assert_eq!(non_hex_failure.detail, TOKEN_HASH_DETAIL);

    let mut new_key_update = update_request("m1");
    new_key_update.key = Some(SecretString::from("sk-new"));
    let new_key_response = update_mapping(&update_state, &admin(), &new_key_update)
        .await
        .expect("a plaintext key is hashed once");
    assert_eq!(new_key_response.id, "m1");
    assert_eq!(update_store.rows()[0].token, hash_token("sk-new"));
}

#[tokio::test]
async fn database_check_precedes_identifier_check() {
    let no_database = state_for(None, None);
    let mut no_database_create = create_request("sub", "u1");
    no_database_create.key = Some(SecretString::from("sk-a"));
    no_database_create.token = Some("a".repeat(64));
    let no_database_failure = create_mapping(&no_database, &admin(), &no_database_create)
        .await
        .expect_err("the database check precedes the identifier check");
    assert_eq!(
        no_database_failure.status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(no_database_failure.detail, DATABASE_MISSING);
}

#[test]
fn update_parses_the_active_flag() {
    let mut false_fields = BTreeMap::new();
    false_fields.insert("id".to_owned(), JsonData::String("m1".to_owned()));
    false_fields.insert("is_active".to_owned(), JsonData::Bool(false));
    let false_request = parse_update_request(&false_fields).expect("the inactive flag parses");
    assert_eq!(false_request.is_active, Some(Nullable::Value(false)));

    let mut absent_fields = BTreeMap::new();
    absent_fields.insert("id".to_owned(), JsonData::String("m1".to_owned()));
    let absent_request = parse_update_request(&absent_fields).expect("the absent flag parses");
    assert_eq!(absent_request.is_active, None);

    let mut null_fields = BTreeMap::new();
    null_fields.insert("id".to_owned(), JsonData::String("m1".to_owned()));
    null_fields.insert("is_active".to_owned(), JsonData::Null);
    let null_request = parse_update_request(&null_fields).expect("the null flag parses");
    assert_eq!(null_request.is_active, Some(Nullable::Null));

    let mut typed_fields = BTreeMap::new();
    typed_fields.insert("id".to_owned(), JsonData::String("m1".to_owned()));
    typed_fields.insert("is_active".to_owned(), JsonData::String("true".to_owned()));
    let typed_error = parse_update_request(&typed_fields).expect_err("a string flag is refused");
    assert_eq!(typed_error.kind, "bool_type");
}
