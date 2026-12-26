#![cfg(test)]

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;

use super::{GroupReadState, info_route, list_route};
use crate::routes::tests::ReplicaPair;

const SIDE_GROUP: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'SIDE-model', '{}', '{"access_groups": ["SIDE-group"]}', 'seed', 'seed');
"#;

fn read_state(store: Option<PostgresStore>) -> Arc<GroupReadState> {
    Arc::new(GroupReadState {
        stores: store.map(|writer| RoutedStores::writer_only(Arc::new(writer))),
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

async fn info_status(read: &Arc<GroupReadState>, group: &str) -> (StatusCode, String) {
    let response = info_route(State(Arc::clone(read)), Path(group.to_owned())).await;
    let status = response.status();
    (status, text_of(response).await)
}

// LiteLLM's access group info reads prisma_client.db, so the replica's groups answer until a probe marks it down
#[tokio::test]
async fn group_info_reads_the_replica() {
    let pair = ReplicaPair::open().await;
    pair.seed(SIDE_GROUP).await;
    let read = Arc::new(GroupReadState {
        stores: Some(pair.stores.clone()),
    });
    let (replica, replica_body) = info_status(&read, "replica-group").await;
    assert_eq!(replica, StatusCode::OK, "{replica_body}");
    assert!(replica_body.contains("replica-model"), "{replica_body}");
    let (writer, writer_body) = info_status(&read, "writer-group").await;
    assert_eq!(writer, StatusCode::NOT_FOUND, "{writer_body}");
    pair.degrade();
    let (fallback, fallback_body) = info_status(&read, "writer-group").await;
    assert_eq!(fallback, StatusCode::OK, "{fallback_body}");
    assert!(fallback_body.contains("writer-model"), "{fallback_body}");
    let (gone, gone_body) = info_status(&read, "replica-group").await;
    assert_eq!(gone, StatusCode::NOT_FOUND, "{gone_body}");
    pair.close().await;
}
