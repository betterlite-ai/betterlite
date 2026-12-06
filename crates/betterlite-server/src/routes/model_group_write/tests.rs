#![cfg(test)]

use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::model_group_data::errors::GroupDataError;
use betterlite_server_management::model_group_write::failure::WriteFailure;
use betterlite_server_management::model_group_write::types::{
    NewModelGroupRequest, UpdateModelGroupRequest,
};
use tokio::sync::Mutex;

use super::{GroupWriteState, create_route, delete_route, update_route};

fn write_state(store: Option<PostgresStore>) -> Arc<GroupWriteState> {
    Arc::new(GroupWriteState {
        store: store.map(Arc::new),
        availability: Availability::default(),
        gate: Mutex::new(()),
        read_through: None,
    })
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a UTF-8 body")
}

fn create_request(
    access_group: &str,
    model_names: Option<Vec<&str>>,
    model_ids: Option<Vec<&str>>,
) -> NewModelGroupRequest {
    NewModelGroupRequest {
        access_group: access_group.to_owned(),
        model_names: model_names.map(|values| values.into_iter().map(str::to_owned).collect()),
        model_ids: model_ids.map(|values| values.into_iter().map(str::to_owned).collect()),
    }
}

#[test]
fn database_is_built_from_the_writer_store() {
    let state = write_state(Some(PostgresStore { pool: None }));
    let database = state.database().expect("the writer store's database");
    database
        .client
        .expect("the writer store becomes both the reader and the writer client");
}

#[tokio::test]
async fn escaped_errors_answer_a_plain_500() {
    let response =
        super::write_response::<String>(Err(WriteFailure::Escaped(GroupDataError::Runtime {
            message: "router read failed".to_owned(),
        })));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(response).await, "Internal Server Error");
}

#[tokio::test]
async fn missing_store_answers_database_not_connected() {
    let state = write_state(None);
    let create = create_route(
        State(Arc::clone(&state)),
        Json(create_request("g", None, Some(vec!["d1"]))),
    )
    .await;
    assert_eq!(create.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(create).await,
        r#"{"detail":{"error":"Database not connected. Cannot create access group."}}"#
    );
    let update = update_route(
        State(Arc::clone(&state)),
        Path("alpha".to_owned()),
        Json(UpdateModelGroupRequest {
            model_names: None,
            model_ids: Some(vec!["d1".to_owned()]),
        }),
    )
    .await;
    assert_eq!(update.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(update).await,
        r#"{"detail":{"error":"Database not connected."}}"#
    );
    let delete = delete_route(State(state), Path("alpha".to_owned())).await;
    assert_eq!(delete.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(delete).await,
        r#"{"detail":{"error":"Database not connected."}}"#
    );
}

async fn blank_name_before_store(state: &Arc<GroupWriteState>) {
    let blank = create_route(
        State(Arc::clone(state)),
        Json(create_request("   ", None, Some(vec!["d1"]))),
    )
    .await;
    assert_eq!(blank.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        text_of(blank).await,
        r#"{"detail":{"error":"access_group is required and cannot be empty"}}"#
    );
}

async fn empty_selection_before_store(state: &Arc<GroupWriteState>) {
    let empty = create_route(
        State(Arc::clone(state)),
        Json(create_request("g", Some(Vec::new()), Some(Vec::new()))),
    )
    .await;
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        text_of(empty).await,
        r#"{"detail":{"error":"Either model_names or model_ids must be provided and non-empty"}}"#
    );
}

async fn missing_names_before_store(state: &Arc<GroupWriteState>) {
    let missing = create_route(
        State(Arc::clone(state)),
        Json(create_request("g", Some(vec!["alpha"]), None)),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        text_of(missing).await,
        r#"{"detail":{"error":"Model(s) not found: alpha"}}"#
    );
}

async fn update_without_lists_before_store(state: &Arc<GroupWriteState>) {
    let update = update_route(
        State(Arc::clone(state)),
        Path("alpha".to_owned()),
        Json(UpdateModelGroupRequest {
            model_names: None,
            model_ids: None,
        }),
    )
    .await;
    assert_eq!(update.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(update).await,
        r#"{"detail":{"error":"Database not connected."}}"#
    );
}

#[tokio::test]
async fn validation_answers_before_the_store_is_read() {
    let state = write_state(None);
    blank_name_before_store(&state).await;
    empty_selection_before_store(&state).await;
    missing_names_before_store(&state).await;
    update_without_lists_before_store(&state).await;
}
