#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::private_json::safe_json::{MAX_JSON_BYTES, MAX_JSON_DEPTH};
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use self::support::{
    admin, admin_context, ask, create_request, delete_request, field, state_for, text_field,
    update_request,
};
use super::cache::JwtMappingCache;
use super::decode::{DecodeError, decode_jwt_mapping_request};
use super::error::JwtMappingStoreError;
use super::fixtures::recording::RecordingCache;
use super::fixtures::rows::{caller, fixed_time, mapping_row};
use super::fixtures::scripted::{FailureKind, Operation, ScriptedStore};
use super::http::CREATE_PATH;
use super::service::read::{info_mapping, list_mappings};
use super::service::{
    CREATE_FORBIDDEN, DELETE_FAILED, DELETE_FORBIDDEN, FOREIGN_KEY_DETAIL, INFO_FORBIDDEN,
    JwtMappingState, LIST_FORBIDDEN, MAPPING_NOT_FOUND, UPDATE_DUPLICATE, UPDATE_FAILED,
    UPDATE_FORBIDDEN, create_mapping as create_mapping_op, delete_mapping as delete_mapping_op,
    update_mapping,
};
use super::store::JwtMappingStore;
use super::store::postgres::PostgresJwtMappings;
use super::types::{CreateJwtMapping, JwtMappingChange, JwtMappingRow, Nullable};

mod errors;
mod http;
mod invalidation;
mod rules;
mod support;

#[tokio::test]
async fn create_mapping() {
    let store = Arc::new(ScriptedStore::new());
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(Arc::clone(&store)), Some(Arc::clone(&cache)));
    let mut request = create_request("sub", "user-1");
    request.key = Some(SecretString::from("sk-plaintext"));
    request.jwt_issuer = Some("https://issuer.example".to_owned());
    request.description = Some("a mapping".to_owned());
    let response = create_mapping_op(&state, &admin(), &request)
        .await
        .expect("the mapping is created");
    assert_eq!(response.jwt_claim_name, "sub");
    assert_eq!(response.jwt_claim_value, "user-1");
    assert_eq!(
        response.jwt_issuer.as_deref(),
        Some("https://issuer.example")
    );
    assert_eq!(response.description.as_deref(), Some("a mapping"));
    assert_eq!(response.created_by.as_deref(), Some("default_user_id"));
    assert_eq!(response.updated_by.as_deref(), Some("default_user_id"));
    assert!(response.is_active);
    let rows = store.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].token, hash_token("sk-plaintext"));
    assert_eq!(
        cache.calls(),
        vec![vec![
            "jwt_key_mapping:https://issuer.example:sub:user-1".to_owned()
        ]]
    );
    assert_eq!(store.events(), vec!["create".to_owned()]);
}

#[tokio::test]
async fn create_mapping_from_hash() {
    let store = Arc::new(ScriptedStore::new());
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(Arc::clone(&store)), Some(Arc::clone(&cache)));
    let hash = "a".repeat(64);
    let mut request = create_request("email", "user@example.com");
    request.token = Some(hash.clone());
    let response = create_mapping_op(&state, &admin(), &request)
        .await
        .expect("the mapping is created from its hash");
    assert_eq!(response.jwt_issuer, None);
    let rows = store.rows();
    assert_eq!(rows[0].token, hash);
    assert_eq!(rows[0].jwt_issuer, "");
    assert_eq!(
        cache.calls(),
        vec![vec!["jwt_key_mapping:email:user@example.com".to_owned()]]
    );
}

#[tokio::test]
async fn duplicate_issuer_claim() {
    let store = Arc::new(ScriptedStore::failing_with(
        Operation::Create,
        FailureKind::Unique,
    ));
    let state = state_for(Some(store), None);
    let mut request = create_request("sub", "user-1");
    request.key = Some(SecretString::from("sk-a"));
    let failure = create_mapping_op(&state, &admin(), &request)
        .await
        .expect_err("the duplicate is refused");
    assert_eq!(failure.status, StatusCode::CONFLICT);
    assert_eq!(
        failure.detail,
        "A mapping for claim 'sub' = 'user-1' already exists for issuer 'None'."
    );

    let unique_store = Arc::new(ScriptedStore::failing_with(
        Operation::Create,
        FailureKind::Unique,
    ));
    let unique_state = state_for(Some(unique_store), None);
    let mut issuer_request = create_request("sub", "user-1");
    issuer_request.key = Some(SecretString::from("sk-b"));
    issuer_request.jwt_issuer = Some("issuer-a".to_owned());
    let unique_failure = create_mapping_op(&unique_state, &admin(), &issuer_request)
        .await
        .expect_err("the duplicate is refused");
    assert_eq!(
        unique_failure.detail,
        "A mapping for claim 'sub' = 'user-1' already exists for issuer 'issuer-a'."
    );
}

#[tokio::test]
async fn duplicate_update_is_refused() {
    let update_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    update_store.set_failing_with(Operation::Update, FailureKind::Unique);
    let update_state = state_for(Some(Arc::clone(&update_store)), None);
    let update_failure = update_mapping(&update_state, &admin(), &update_request("m1"))
        .await
        .expect_err("the duplicate update is refused");
    assert_eq!(update_failure.status, StatusCode::CONFLICT);
    assert_eq!(update_failure.detail, UPDATE_DUPLICATE);
    assert_eq!(
        update_store.events(),
        vec!["find_unique".to_owned(), "update".to_owned()]
    );

    let unchanged_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let unchanged_state = state_for(Some(unchanged_store), None);
    let response = update_mapping(&unchanged_state, &admin(), &update_request("m1"))
        .await
        .expect("the unchanged update succeeds");
    assert_eq!(response.jwt_claim_name, "sub");
}

#[tokio::test]
async fn update_invalidates_old() {
    let mut row = mapping_row("m1", "sub", "user-1");
    row.jwt_issuer = "issuer-a".to_owned();
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(Arc::clone(&store)), Some(Arc::clone(&cache)));
    let mut request = update_request("m1");
    request.jwt_issuer = Some(Nullable::Value("issuer-b".to_owned()));
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the issuer changes");
    assert_eq!(response.jwt_issuer.as_deref(), Some("issuer-b"));
    assert_eq!(response.updated_at, fixed_time(1));
    assert_eq!(
        cache.calls(),
        vec![vec![
            "jwt_key_mapping:issuer-a:sub:user-1".to_owned(),
            "jwt_key_mapping:issuer-b:sub:user-1".to_owned(),
        ]]
    );
    assert_eq!(
        store.events(),
        vec!["find_unique".to_owned(), "update".to_owned()]
    );
}

#[tokio::test]
async fn update_evicts_description() {
    let mut row = mapping_row("m1", "sub", "user-1");
    row.jwt_issuer = "issuer-b".to_owned();
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(store), Some(Arc::clone(&cache)));
    let mut request = update_request("m1");
    request.description = Some(Nullable::Value("changed".to_owned()));
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the description changes");
    assert_eq!(response.description.as_deref(), Some("changed"));
    assert_eq!(
        cache.calls(),
        vec![vec!["jwt_key_mapping:issuer-b:sub:user-1".to_owned()]]
    );
}

#[tokio::test]
async fn update_resets_issuer() {
    let mut row = mapping_row("m1", "sub", "user-1");
    row.jwt_issuer = "issuer-b".to_owned();
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(Arc::clone(&store)), Some(Arc::clone(&cache)));
    let mut request = update_request("m1");
    request.jwt_issuer = Some(Nullable::Null);
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the issuer resets");
    assert_eq!(response.jwt_issuer, None);
    let rows = store.rows();
    assert_eq!(rows[0].jwt_issuer, "");
    assert_eq!(
        cache.calls(),
        vec![vec![
            "jwt_key_mapping:issuer-b:sub:user-1".to_owned(),
            "jwt_key_mapping:sub:user-1".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn update_keeps_issuer() {
    let mut row = mapping_row("m2", "email", "user@example.com");
    row.jwt_issuer = "issuer-c".to_owned();
    let store = Arc::new(ScriptedStore::with_rows(vec![row]));
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(store), Some(Arc::clone(&cache)));
    let mut request = update_request("m2");
    request.description = Some(Nullable::Value("kept issuer".to_owned()));
    let response = update_mapping(&state, &admin(), &request)
        .await
        .expect("the issuer is untouched");
    assert_eq!(response.jwt_issuer.as_deref(), Some("issuer-c"));
    assert_eq!(
        cache.calls(),
        vec![vec![
            "jwt_key_mapping:issuer-c:email:user@example.com".to_owned()
        ]]
    );
}

#[tokio::test]
async fn delete_mapping() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let cache = Arc::new(RecordingCache::new());
    let state = state_for(Some(Arc::clone(&store)), Some(Arc::clone(&cache)));
    let response = delete_mapping_op(&state, &admin(), &delete_request("m1"))
        .await
        .expect("the mapping is deleted");
    assert_eq!(response.status, "success");
    assert!(store.rows().is_empty());
    assert_eq!(
        cache.calls(),
        vec![vec!["jwt_key_mapping:sub:u1".to_owned()]]
    );
    assert_eq!(
        store.events(),
        vec!["find_unique".to_owned(), "delete".to_owned()]
    );

    let failure = delete_mapping_op(&state, &admin(), &delete_request("m1"))
        .await
        .expect_err("the mapping is gone");
    assert_eq!(failure.status, StatusCode::NOT_FOUND);
    assert_eq!(failure.detail, MAPPING_NOT_FOUND);
}

#[tokio::test]
async fn delete_write_failures_are_internal_errors() {
    let read_store = Arc::new(ScriptedStore::failing(Operation::FindUnique));
    let read_state = state_for(Some(read_store), None);
    let read_failure = delete_mapping_op(&read_state, &admin(), &delete_request("m1"))
        .await
        .expect_err("the read fails");
    assert_eq!(read_failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(read_failure.detail, DELETE_FAILED);

    let failed_delete_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    failed_delete_store.set_failing_with(Operation::Delete, FailureKind::Database);
    let failed_delete_state = state_for(Some(Arc::clone(&failed_delete_store)), None);
    let delete_failure = delete_mapping_op(&failed_delete_state, &admin(), &delete_request("m1"))
        .await
        .expect_err("the delete fails");
    assert_eq!(delete_failure.detail, DELETE_FAILED);
    assert_eq!(failed_delete_store.rows().len(), 1);
}

#[tokio::test]
async fn paginated_list() {
    let rows = (0_u32..5)
        .map(|hour| {
            let mut row = mapping_row(&format!("m{hour}"), "sub", &format!("u{hour}"));
            row.created_at = fixed_time(hour);
            row.updated_at = fixed_time(hour);
            row
        })
        .collect();
    let store = Arc::new(ScriptedStore::with_rows(rows));
    let state = state_for(Some(Arc::clone(&store)), None);
    let viewer = caller("viewer", UserRole::ProxyAdminViewer).expect("the viewer caller");
    let page = list_mappings(&state, &viewer, 1, 2)
        .await
        .expect("the first page");
    assert_eq!(page.total_count, 5);
    assert_eq!(page.current_page, 1);
    assert_eq!(page.total_pages, 3);
    let ids: Vec<&str> = page.mappings.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, vec!["m4", "m3"]);

    let last_page = list_mappings(&state, &viewer, 3, 2)
        .await
        .expect("the last page");
    assert_eq!(last_page.mappings.len(), 1);
    assert_eq!(last_page.mappings[0].id, "m0");
    assert_eq!(last_page.total_pages, 3);
}

#[tokio::test]
async fn paginated_list_past_the_end() {
    let rows = (0_u32..5)
        .map(|hour| {
            let mut row = mapping_row(&format!("m{hour}"), "sub", &format!("u{hour}"));
            row.created_at = fixed_time(hour);
            row.updated_at = fixed_time(hour);
            row
        })
        .collect();
    let store = Arc::new(ScriptedStore::with_rows(rows));
    let state = state_for(Some(store), None);
    let viewer = caller("viewer", UserRole::ProxyAdminViewer).expect("the viewer caller");
    let past_end_page = list_mappings(&state, &viewer, 4, 2)
        .await
        .expect("the page past the end");
    assert!(past_end_page.mappings.is_empty());
    assert_eq!(past_end_page.current_page, 4);
    assert_eq!(past_end_page.total_pages, 3);

    let empty = Arc::new(ScriptedStore::new());
    let empty_state = state_for(Some(empty), None);
    let empty_page = list_mappings(&empty_state, &viewer, 1, 50)
        .await
        .expect("the empty list");
    assert_eq!(empty_page.total_count, 0);
    assert_eq!(empty_page.total_pages, 0);
    assert!(empty_page.mappings.is_empty());
}

#[tokio::test]
async fn non_admin_denied() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let state = state_for(Some(store), None);
    let internal = caller("ordinary", UserRole::InternalUser).expect("the internal caller");
    let create_failure = create_mapping_op(&state, &internal, &create_request("sub", "u1"))
        .await
        .expect_err("an ordinary caller cannot create");
    assert_eq!(create_failure.status, StatusCode::FORBIDDEN);
    assert_eq!(create_failure.detail, CREATE_FORBIDDEN);
    let update_failure = update_mapping(&state, &internal, &update_request("m1"))
        .await
        .expect_err("an ordinary caller cannot update");
    assert_eq!(update_failure.detail, UPDATE_FORBIDDEN);
    let delete_failure = delete_mapping_op(&state, &internal, &delete_request("m1"))
        .await
        .expect_err("an ordinary caller cannot delete");
    assert_eq!(delete_failure.detail, DELETE_FORBIDDEN);
    let list_failure = list_mappings(&state, &internal, 1, 50)
        .await
        .expect_err("an ordinary caller cannot list");
    assert_eq!(list_failure.detail, LIST_FORBIDDEN);
    let info_failure = info_mapping(&state, &internal, "m1")
        .await
        .expect_err("an ordinary caller cannot read info");
    assert_eq!(info_failure.detail, INFO_FORBIDDEN);
}

#[tokio::test]
async fn admin_viewer_reads_but_cannot_create() {
    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let state = state_for(Some(store), None);
    let viewer = caller("viewer", UserRole::ProxyAdminViewer).expect("the viewer caller");
    let viewer_failure = create_mapping_op(&state, &viewer, &create_request("sub", "u2"))
        .await
        .expect_err("an admin viewer cannot create");
    assert_eq!(viewer_failure.detail, CREATE_FORBIDDEN);
    list_mappings(&state, &viewer, 1, 50)
        .await
        .expect("an admin viewer can list");
    info_mapping(&state, &viewer, "m1")
        .await
        .expect("an admin viewer can read info");
}

#[tokio::test]
async fn role_check_precedes_database_check() {
    let no_database = state_for(None, None);
    let internal = caller("ordinary", UserRole::InternalUser).expect("the internal caller");
    let no_database_failure =
        create_mapping_op(&no_database, &internal, &create_request("sub", "u1"))
            .await
            .expect_err("the role check precedes the database check");
    assert_eq!(no_database_failure.status, StatusCode::FORBIDDEN);
    assert_eq!(no_database_failure.detail, CREATE_FORBIDDEN);
}

#[tokio::test]
async fn unknown_key() {
    let store = Arc::new(ScriptedStore::failing_with(
        Operation::Create,
        FailureKind::ForeignKey,
    ));
    let state = state_for(Some(Arc::clone(&store)), None);
    let mut request = create_request("sub", "u1");
    request.token = Some("b".repeat(64));
    let failure = create_mapping_op(&state, &admin(), &request)
        .await
        .expect_err("the foreign key is refused");
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(failure.detail, FOREIGN_KEY_DETAIL);
    assert_eq!(store.events(), vec!["create".to_owned()]);
    assert!(store.rows().is_empty());

    let foreign_update_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    foreign_update_store.set_failing_with(Operation::Update, FailureKind::ForeignKey);
    let foreign_update_state = state_for(Some(foreign_update_store), None);
    let mut update_patch = update_request("m1");
    update_patch.token = Some("c".repeat(64));
    let foreign_failure = update_mapping(&foreign_update_state, &admin(), &update_patch)
        .await
        .expect_err("the foreign key is refused");
    assert_eq!(foreign_failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(foreign_failure.detail, FOREIGN_KEY_DETAIL);
}

#[tokio::test]
async fn postgres_failure_effects() {
    let (fixture, mappings, port) = failure_setup().await;
    let created =
        create_mapping_row(&mappings, "mapping-failure", "", "sk-postgres", "before").await;
    let state = failing_state(port);
    let mut update_patch = update_request("mapping-failure");
    update_patch.description = Some(Nullable::Value("after-failure".to_owned()));
    let update_failure = update_mapping(&state, &admin(), &update_patch)
        .await
        .expect_err("the eviction fails after the commit");
    assert_eq!(update_failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(update_failure.detail, UPDATE_FAILED);
    let stored = mappings
        .find_unique("mapping-failure")
        .await
        .expect("the row read")
        .expect("the row");
    assert_eq!(stored.description.as_deref(), Some("after-failure"));
    assert_eq!(stored.updated_by.as_deref(), Some("default_user_id"));
    fixture.close_async().await.expect("the fixture teardown");
    assert_eq!(created.jwt_claim_name, "sub");
}

#[tokio::test]
async fn postgres_eviction_failure_after_delete() {
    let (fixture, mappings, port) = failure_setup().await;
    create_mapping_row(&mappings, "mapping-failure", "", "sk-postgres", "before").await;
    let state = failing_state(port);
    let delete_failure = delete_mapping_op(&state, &admin(), &delete_request("mapping-failure"))
        .await
        .expect_err("the eviction fails after the delete");
    assert_eq!(delete_failure.detail, DELETE_FAILED);
    let gone = mappings
        .find_unique("mapping-failure")
        .await
        .expect("the row read");
    assert!(gone.is_none());
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_unknown_key_rejected() {
    let (fixture, mappings, port) = failure_setup().await;
    let state = failing_state(port);
    let unknown = "d".repeat(64);
    let mut create_patch = create_request("sub", "user-2");
    create_patch.token = Some(unknown);
    let create_failure = create_mapping_op(&state, &admin(), &create_patch)
        .await
        .expect_err("the foreign key rejects the unknown key");
    assert_eq!(create_failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(create_failure.detail, FOREIGN_KEY_DETAIL);
    assert_eq!(mappings.count().await.expect("the row count"), 0);
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let (fixture, mappings) = pinned_setup().await;
    let created = create_mapping_row(
        &mappings,
        "mapping-pinned",
        "https://issuer.example",
        "sk-pinned",
        "pinned",
    )
    .await;
    assert_eq!(created.id, "mapping-pinned");
    assert!(created.is_active);
    assert_eq!(created.token, hash_token("sk-pinned"));

    let client = mappings.store.session().await.expect("a database session");
    let row = client
        .query_one(
            r#"SELECT "jwt_issuer", "jwt_claim_name", "jwt_claim_value", "token", "description", "is_active", "created_by", "updated_by" FROM "LiteLLM_JWTKeyMapping" WHERE "id" = $1"#,
            &[&"mapping-pinned"],
        )
        .await
        .expect("the pinned row");
    let issuer: String = row.try_get(0).expect("the issuer");
    assert_eq!(issuer, "https://issuer.example");
    let stored_token: String = row.try_get(3).expect("the token");
    assert_eq!(stored_token, hash_token("sk-pinned"));
    let description: Option<String> = row.try_get(4).expect("the description");
    assert_eq!(description.as_deref(), Some("pinned"));
    let is_active: bool = row.try_get(5).expect("the active flag");
    assert!(is_active);
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_pinned_columns() {
    let (fixture, store) = pinned_database().await;
    let client = store.session().await.expect("a database session");
    let columns = client
        .query(
            r#"SELECT "column_name", "is_nullable" FROM "information_schema"."columns" WHERE "table_name" = 'LiteLLM_JWTKeyMapping' ORDER BY "ordinal_position""#,
            &[],
        )
        .await
        .expect("the catalog columns");
    assert_eq!(columns.len(), 11);
    let nullability: BTreeMap<String, String> = columns
        .iter()
        .map(|column| {
            let name: String = column.try_get(0).expect("the column name");
            let nullable: String = column.try_get(1).expect("the nullability");
            (name, nullable)
        })
        .collect();
    assert_eq!(
        nullability["jwt_issuer"], "NO",
        "jwt_issuer is not nullable"
    );
    assert_eq!(nullability["is_active"], "NO", "is_active is not nullable");
    assert_eq!(nullability["description"], "YES", "description is nullable");
    assert_eq!(nullability["created_by"], "YES", "created_by is nullable");
    assert_eq!(nullability["updated_by"], "YES", "updated_by is nullable");
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_pinned_constraints() {
    let (fixture, store) = pinned_database().await;
    let client = store.session().await.expect("a database session");
    let unique_indexes = client
        .query(
            r#"SELECT "indexdef" FROM "pg_indexes" WHERE "tablename" = 'LiteLLM_JWTKeyMapping'"#,
            &[],
        )
        .await
        .expect("the catalog indexes");
    let unique = unique_indexes
        .iter()
        .map(|index| index.try_get::<usize, String>(0).expect("the index text"))
        .any(|text| text.contains("UNIQUE") && text.contains("jwt_issuer"));
    assert!(unique, "the issuer-scoped unique index is pinned");
    let foreign_keys = client
        .query_one(
            r#"SELECT COUNT(*)::bigint FROM "pg_constraint" WHERE "conrelid" = '"LiteLLM_JWTKeyMapping"'::regclass AND "contype" = 'f'"#,
            &[],
        )
        .await
        .expect("the foreign key count");
    let foreign: i64 = foreign_keys.try_get(0).expect("the count");
    assert_eq!(foreign, 1);
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_unique_constraint() {
    let (fixture, mappings) = pinned_setup().await;
    create_mapping_row(
        &mappings,
        "mapping-pinned",
        "https://issuer.example",
        "sk-pinned",
        "pinned",
    )
    .await;
    let duplicate = mappings
        .create(CreateJwtMapping {
            id: "mapping-duplicate".to_owned(),
            jwt_issuer: "https://issuer.example".to_owned(),
            jwt_claim_name: "sub".to_owned(),
            jwt_claim_value: "user-1".to_owned(),
            token: hash_token("sk-pinned"),
            description: None,
            created_by: None,
            updated_by: None,
        })
        .await
        .expect_err("the unique constraint refuses the duplicate");
    assert!(matches!(duplicate, JwtMappingStoreError::Unique(_)));
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_foreign_key_constraint() {
    let (fixture, mappings) = pinned_setup().await;
    let missing = "e".repeat(64);
    let foreign_failure = mappings
        .create(CreateJwtMapping {
            id: "mapping-foreign".to_owned(),
            jwt_issuer: String::new(),
            jwt_claim_name: "email".to_owned(),
            jwt_claim_value: "user@example.com".to_owned(),
            token: missing,
            description: None,
            created_by: None,
            updated_by: None,
        })
        .await
        .expect_err("the foreign key refuses the unknown token");
    assert!(matches!(
        foreign_failure,
        JwtMappingStoreError::ForeignKey(_)
    ));
    fixture.close_async().await.expect("the fixture teardown");
}

#[tokio::test]
async fn postgres_pagination_and_update() {
    let (fixture, mappings) = pinned_setup().await;
    let created = create_mapping_row(
        &mappings,
        "mapping-pinned",
        "https://issuer.example",
        "sk-pinned",
        "pinned",
    )
    .await;
    let page = mappings.find_many(0, 10).await.expect("the first page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, "mapping-pinned");
    assert_eq!(mappings.count().await.expect("the count"), 1);
    let updated = mappings
        .update(
            "mapping-pinned",
            JwtMappingChange {
                jwt_issuer: Some(String::new()),
                description: Some(None),
                is_active: Some(Some(false)),
                token: None,
                updated_by: Some("updater".to_owned()),
            },
        )
        .await
        .expect("the update")
        .expect("the updated row");
    assert_eq!(updated.jwt_issuer, "");
    assert_eq!(updated.description, None);
    assert!(!updated.is_active);
    assert_eq!(updated.updated_by.as_deref(), Some("updater"));
    assert_eq!(updated.created_at, created.created_at);
    mappings.delete("mapping-pinned").await.expect("the delete");
    assert_eq!(mappings.count().await.expect("the count"), 0);
    fixture.close_async().await.expect("the fixture teardown");
}

#[test]
fn mapping_body_limits() {
    let valid = br#"{"jwt_claim_name": "sub"}"#;
    let mut padded = valid.to_vec();
    padded.resize(MAX_JSON_BYTES, b' ');
    decode_jwt_mapping_request(&padded).expect("a document at the byte bound decodes");
    padded.push(b' ');
    assert!(matches!(
        decode_jwt_mapping_request(&padded),
        Err(DecodeError::Bounded(_))
    ));

    let mut bounded = String::from(r#"{"a": "#);
    bounded.push_str(&"[".repeat(MAX_JSON_DEPTH - 1));
    bounded.push('0');
    bounded.push_str(&"]".repeat(MAX_JSON_DEPTH - 1));
    bounded.push('}');
    decode_jwt_mapping_request(bounded.as_bytes()).expect("a document at the depth bound decodes");
    let mut deep = String::from(r#"{"a": "#);
    deep.push_str(&"[".repeat(MAX_JSON_DEPTH));
    deep.push('0');
    deep.push_str(&"]".repeat(MAX_JSON_DEPTH));
    deep.push('}');
    assert!(matches!(
        decode_jwt_mapping_request(deep.as_bytes()),
        Err(DecodeError::Bounded(_))
    ));
}

#[test]
fn mapping_document_errors() {
    assert!(matches!(
        decode_jwt_mapping_request(br#"{"jwt_claim_name": "#),
        Err(DecodeError::Document(_))
    ));
    assert!(matches!(
        decode_jwt_mapping_request(b"[]"),
        Err(DecodeError::NotAnObject)
    ));
    let duplicate =
        decode_jwt_mapping_request(br#"{"jwt_claim_name": "first", "jwt_claim_name": "last"}"#)
            .expect("the last duplicate wins");
    let JsonData::Object(fields) = duplicate.json else {
        panic!("the duplicate document is an object")
    };
    assert_eq!(
        fields.get("jwt_claim_name"),
        Some(&JsonData::String("last".to_owned()))
    );
}

#[tokio::test]
async fn mapping_http_limits() {
    let oversized = vec![b' '; MAX_JSON_BYTES + 1];
    let body = String::from_utf8(oversized).expect("spaces are UTF-8");
    let (status, response) = ask(None, &admin_context(), "POST", CREATE_PATH, &body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let Json::List(issues) = field(&response, "detail") else {
        panic!("the validation detail is a list")
    };
    assert_eq!(text_field(&issues[0], "type"), "value_error");

    let (missing_claim_status, _) = ask(
        None,
        &admin_context(),
        "POST",
        CREATE_PATH,
        r#"{"jwt_claim_name": "sub"}"#,
    )
    .await;
    assert_eq!(missing_claim_status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[rstest]
fn replays_the_jwt_mapping_api_corpus(#[files("fuzz/corpus/jwt_mapping_api/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("a corpus seed is readable");
    let _decoded = decode_jwt_mapping_request(&bytes);
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn postgres_store() -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["jwt-mapping-api-postgres-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the database fixture");
    let pool = Pool::builder(Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    ))
    .max_size(2)
    .build()
    .expect("the database pool");
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

async fn seed_verification_token(store: &PostgresStore, token: &str) {
    let client = store.session().await.expect("a database session");
    client
        .execute(
            r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id") VALUES ($1, $2)"#,
            &[&token, &"user-1"],
        )
        .await
        .expect("the verification token row");
}

fn failing_state(port: Arc<dyn JwtMappingStore>) -> JwtMappingState {
    let cache_port: Arc<dyn JwtMappingCache> = Arc::new(RecordingCache::failing());
    JwtMappingState {
        store: Some(port),
        cache: Some(cache_port),
    }
}

async fn failure_setup() -> (
    PostgresFixture,
    PostgresJwtMappings,
    Arc<dyn JwtMappingStore>,
) {
    let (fixture, store) = postgres_store().await;
    let token = hash_token("sk-postgres");
    seed_verification_token(&store, &token).await;
    let mappings = PostgresJwtMappings {
        store: Arc::clone(&store),
    };
    let port: Arc<dyn JwtMappingStore> = Arc::new(PostgresJwtMappings { store });
    (fixture, mappings, port)
}

async fn create_mapping_row(
    mappings: &PostgresJwtMappings,
    id: &str,
    issuer: &str,
    token: &str,
    description: &str,
) -> JwtMappingRow {
    let row = CreateJwtMapping {
        id: id.to_owned(),
        jwt_issuer: issuer.to_owned(),
        jwt_claim_name: "sub".to_owned(),
        jwt_claim_value: "user-1".to_owned(),
        token: hash_token(token),
        description: Some(description.to_owned()),
        created_by: Some("default_user_id".to_owned()),
        updated_by: Some("default_user_id".to_owned()),
    };
    mappings.create(row).await.expect("the mapping row")
}

async fn pinned_database() -> (PostgresFixture, Arc<PostgresStore>) {
    let (fixture, store) = postgres_store().await;
    seed_verification_token(&store, &hash_token("sk-pinned")).await;
    (fixture, store)
}

async fn pinned_setup() -> (PostgresFixture, PostgresJwtMappings) {
    let (fixture, store) = pinned_database().await;
    let mappings = PostgresJwtMappings { store };
    (fixture, mappings)
}
