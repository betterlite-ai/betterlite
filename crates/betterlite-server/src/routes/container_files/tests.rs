#![cfg(test)]

use std::sync::Arc;

use betterlite_core::api::container_ownership::CONTAINER_OBJECT_PURPOSE;
use betterlite_core::api::container_ownership::repository::{
    ContainerObjectTable as _, ContainerOwnerUpdate, ContainerOwnerWrite,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::decisions::Json;

use super::Objects;
use crate::routes::tests::ReplicaPair;

#[test]
fn unavailable_without_database() {
    let objects = Objects(None);
    objects.availability().unwrap_err();
}

#[tokio::test]
async fn reads_current_owner_and_id() {
    let pair = ReplicaPair::open().await;
    let writer = Arc::clone(&pair.stores.writer);
    let objects = Objects(Some(RoutedStores::writer_only(writer)));
    let id = "container:openai:cntr_private";
    let purpose = CONTAINER_OBJECT_PURPOSE;
    let write = ContainerOwnerWrite {
        model_object_id: id.to_owned(),
        unified_object_id: "cntr_private".to_owned(),
        file_object: Json::Null,
        file_purpose: purpose.to_owned(),
        created_by: "alice".to_owned(),
        updated_by: "alice".to_owned(),
    };
    objects.create(write).await.unwrap();
    assert_eq!(
        objects.find_owned(vec!["alice".to_owned()]).await.unwrap(),
        [id]
    );
    let update = ContainerOwnerUpdate {
        model_object_id: id.to_owned(),
        unified_object_id: "cntr_managed".to_owned(),
        file_object: Json::Null,
        updated_by: "bob".to_owned(),
    };
    objects.update(update).await.unwrap();
    let row = objects.find_row(id, Some(purpose)).await.unwrap().unwrap();
    assert_eq!(row.created_by.as_deref(), Some("alice"));
    assert_eq!(row.unified_object_id.as_deref(), Some("cntr_managed"));
    assert!(objects.find_row(id, Some("file")).await.unwrap().is_none());
    drop(objects);
    pair.close().await;
}
