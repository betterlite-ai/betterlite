#![cfg(test)]

use std::sync::Arc;

use betterlite_core::api::container_ownership::CONTAINER_OBJECT_PURPOSE;
use betterlite_core::api::container_ownership::repository::{
    ContainerObjectTable as _, ContainerOwnerUpdate, ContainerOwnerWrite,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::decisions::Json;

use super::Rows;
use crate::routes::tests::ReplicaPair;

#[test]
fn no_database_is_unavailable() {
    let rows = Rows(None);
    rows.availability().unwrap_err();
}

#[tokio::test]
async fn writes_feed_access_and_list() {
    let databases = ReplicaPair::open().await;
    let rows = Rows(Some(RoutedStores::writer_only(Arc::clone(
        &databases.stores.writer,
    ))));
    rows.availability().unwrap();
    let write = ContainerOwnerWrite {
        unified_object_id: "original".to_owned(),
        model_object_id: "cntr_1".to_owned(),
        file_object: Json::Null,
        file_purpose: CONTAINER_OBJECT_PURPOSE.to_owned(),
        created_by: "alice".to_owned(),
        updated_by: "alice".to_owned(),
    };
    rows.create(write).await.unwrap();
    let owned = rows.find_owned(vec!["alice".to_owned()]).await.unwrap();
    assert_eq!(owned, ["cntr_1"]);
    let update = ContainerOwnerUpdate {
        model_object_id: "cntr_1".to_owned(),
        unified_object_id: "managed".to_owned(),
        file_object: Json::Null,
        updated_by: "bob".to_owned(),
    };
    rows.update(update).await.unwrap();
    let record = rows
        .find_row("cntr_1", Some(CONTAINER_OBJECT_PURPOSE))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.created_by.as_deref(), Some("alice"));
    assert_eq!(record.unified_object_id.as_deref(), Some("managed"));
    drop(rows);
    databases.close().await;
}
