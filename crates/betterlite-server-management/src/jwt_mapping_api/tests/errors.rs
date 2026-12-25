use std::sync::Arc;

use axum::http::StatusCode;
use secrecy::SecretString;

use crate::jwt_mapping_api::fixtures::rows::mapping_row;
use crate::jwt_mapping_api::fixtures::scripted::{FailureKind, Operation, ScriptedStore};
use crate::jwt_mapping_api::service::read::{info_mapping, list_mappings};
use crate::jwt_mapping_api::service::{
    CREATE_FAILED, DATABASE_MISSING, INFO_FAILED, LIST_FAILED, MAPPING_NOT_FOUND, UPDATE_FAILED,
    create_mapping, delete_mapping, update_mapping,
};

use super::support::{admin, create_request, delete_request, state_for, update_request};

#[tokio::test]
async fn operation_errors() {
    let no_database = state_for(None, None);
    let create_failure = create_mapping(&no_database, &admin(), &create_request("sub", "u1"))
        .await
        .expect_err("create needs a database");
    assert_eq!(create_failure.detail, DATABASE_MISSING);
    let update_failure = update_mapping(&no_database, &admin(), &update_request("m1"))
        .await
        .expect_err("update needs a database");
    assert_eq!(update_failure.detail, DATABASE_MISSING);
    let delete_failure = delete_mapping(&no_database, &admin(), &delete_request("m1"))
        .await
        .expect_err("delete needs a database");
    assert_eq!(delete_failure.detail, DATABASE_MISSING);
    let list_failure = list_mappings(&no_database, &admin(), 1, 50)
        .await
        .expect_err("list needs a database");
    assert_eq!(list_failure.detail, DATABASE_MISSING);
    let info_failure = info_mapping(&no_database, &admin(), "m1")
        .await
        .expect_err("info needs a database");
    assert_eq!(info_failure.detail, DATABASE_MISSING);
}

#[tokio::test]
async fn write_failures_are_internal_errors() {
    let create_store = Arc::new(ScriptedStore::failing(Operation::Create));
    let create_state = state_for(Some(create_store), None);
    let mut create_patch = create_request("sub", "u1");
    create_patch.key = Some(SecretString::from("sk-failing"));
    let write_failure = create_mapping(&create_state, &admin(), &create_patch)
        .await
        .expect_err("the create write fails");
    assert_eq!(write_failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(write_failure.detail, CREATE_FAILED);

    let update_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    update_store.set_failing_with(Operation::Update, FailureKind::Database);
    let update_state = state_for(Some(update_store), None);
    let update_write_failure = update_mapping(&update_state, &admin(), &update_request("m1"))
        .await
        .expect_err("the update write fails");
    assert_eq!(update_write_failure.detail, UPDATE_FAILED);
}

#[tokio::test]
async fn missing_rows_are_not_found() {
    let missing_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let missing_state = state_for(Some(missing_store), None);
    let missing_failure = update_mapping(&missing_state, &admin(), &update_request("missing"))
        .await
        .expect_err("a missing row is a 404");
    assert_eq!(missing_failure.status, StatusCode::NOT_FOUND);
    assert_eq!(missing_failure.detail, MAPPING_NOT_FOUND);

    let no_row_store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    no_row_store.set_update_result_missing(true);
    let no_row_state = state_for(Some(no_row_store), None);
    let no_row_failure = update_mapping(&no_row_state, &admin(), &update_request("m1"))
        .await
        .expect_err("an update that answers no row is a 404");
    assert_eq!(no_row_failure.status, StatusCode::NOT_FOUND);
    assert_eq!(no_row_failure.detail, MAPPING_NOT_FOUND);
}

#[tokio::test]
async fn read_failures_are_internal_errors() {
    let find_many_store = Arc::new(ScriptedStore::failing(Operation::FindMany));
    let find_many_state = state_for(Some(find_many_store), None);
    let find_many_failure = list_mappings(&find_many_state, &admin(), 1, 50)
        .await
        .expect_err("the list read fails");
    assert_eq!(find_many_failure.detail, LIST_FAILED);

    let count_store = Arc::new(ScriptedStore::failing(Operation::Count));
    let count_state = state_for(Some(count_store), None);
    let count_failure = list_mappings(&count_state, &admin(), 1, 50)
        .await
        .expect_err("the count fails");
    assert_eq!(count_failure.detail, LIST_FAILED);

    let find_unique_store = Arc::new(ScriptedStore::failing(Operation::FindUnique));
    let find_unique_state = state_for(Some(find_unique_store), None);
    let find_unique_failure = info_mapping(&find_unique_state, &admin(), "m1")
        .await
        .expect_err("the info read fails");
    assert_eq!(find_unique_failure.detail, INFO_FAILED);
}
