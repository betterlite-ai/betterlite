use std::sync::Arc;

use axum::http::StatusCode;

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
    let failure = create_mapping(&no_database, &admin(), &create_request("sub", "u1"))
        .await
        .expect_err("create needs a database");
    assert_eq!(failure.detail, DATABASE_MISSING);
    let failure = update_mapping(&no_database, &admin(), &update_request("m1"))
        .await
        .expect_err("update needs a database");
    assert_eq!(failure.detail, DATABASE_MISSING);
    let failure = delete_mapping(&no_database, &admin(), &delete_request("m1"))
        .await
        .expect_err("delete needs a database");
    assert_eq!(failure.detail, DATABASE_MISSING);
    let failure = list_mappings(&no_database, &admin(), 1, 50)
        .await
        .expect_err("list needs a database");
    assert_eq!(failure.detail, DATABASE_MISSING);
    let failure = info_mapping(&no_database, &admin(), "m1")
        .await
        .expect_err("info needs a database");
    assert_eq!(failure.detail, DATABASE_MISSING);

    let store = Arc::new(ScriptedStore::failing(Operation::Create));
    let state = state_for(Some(store), None);
    let failure = create_mapping(&state, &admin(), &create_request("sub", "u1"))
        .await
        .expect_err("the create write fails");
    assert_eq!(failure.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure.detail, CREATE_FAILED);

    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    store.set_failing_with(Operation::Update, FailureKind::Database);
    let state = state_for(Some(store), None);
    let failure = update_mapping(&state, &admin(), &update_request("m1"))
        .await
        .expect_err("the update write fails");
    assert_eq!(failure.detail, UPDATE_FAILED);

    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    let state = state_for(Some(store), None);
    let failure = update_mapping(&state, &admin(), &update_request("missing"))
        .await
        .expect_err("a missing row is a 404");
    assert_eq!(failure.status, StatusCode::NOT_FOUND);
    assert_eq!(failure.detail, MAPPING_NOT_FOUND);

    let store = Arc::new(ScriptedStore::with_rows(vec![mapping_row(
        "m1", "sub", "u1",
    )]));
    store.set_update_result_missing(true);
    let state = state_for(Some(store), None);
    let failure = update_mapping(&state, &admin(), &update_request("m1"))
        .await
        .expect_err("an update that answers no row is a 404");
    assert_eq!(failure.status, StatusCode::NOT_FOUND);
    assert_eq!(failure.detail, MAPPING_NOT_FOUND);

    let store = Arc::new(ScriptedStore::failing(Operation::FindMany));
    let state = state_for(Some(store), None);
    let failure = list_mappings(&state, &admin(), 1, 50)
        .await
        .expect_err("the list read fails");
    assert_eq!(failure.detail, LIST_FAILED);

    let store = Arc::new(ScriptedStore::failing(Operation::Count));
    let state = state_for(Some(store), None);
    let failure = list_mappings(&state, &admin(), 1, 50)
        .await
        .expect_err("the count fails");
    assert_eq!(failure.detail, LIST_FAILED);

    let store = Arc::new(ScriptedStore::failing(Operation::FindUnique));
    let state = state_for(Some(store), None);
    let failure = info_mapping(&state, &admin(), "m1")
        .await
        .expect_err("the info read fails");
    assert_eq!(failure.detail, INFO_FAILED);
}
