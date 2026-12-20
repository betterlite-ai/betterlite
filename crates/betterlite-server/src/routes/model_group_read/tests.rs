#![cfg(test)]

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;

use super::{GroupReadState, info_route, list_route};

fn read_state(store: Option<PostgresStore>) -> Arc<GroupReadState> {
    Arc::new(GroupReadState {
        store: store.map(Arc::new),
        availability: Availability::default(),
    })
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a UTF-8 body")
}

#[tokio::test]
async fn missing_store_answers_database_not_connected() {
    let read = read_state(None);

    let list = list_route(State(Arc::clone(&read))).await;
    assert_eq!(list.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(list).await,
        r#"{"detail":{"error":"Database not connected."}}"#
    );

    let info = info_route(State(read), Path("alpha".to_owned())).await;
    assert_eq!(info.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text_of(info).await,
        r#"{"detail":{"error":"Database not connected."}}"#
    );
}

#[tokio::test]
async fn connected_store_without_a_pool_reports_the_query_failure() {
    let read = read_state(Some(PostgresStore { pool: None }));

    let response = list_route(State(read)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = text_of(response).await;
    assert!(
        body.contains("Failed to list access groups"),
        "the wrapped read failure, not the missing database answer: {body}"
    );
}
