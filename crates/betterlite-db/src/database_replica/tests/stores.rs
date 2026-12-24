#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use super::fixtures::postgres::{ReplicaCase, close_case, replica_case};
use crate::auxiliary_repository::bindings::GuardrailsTable;
use crate::auxiliary_repository::repository::PrismaTableRepository;
use crate::budget_permission_rows::JsonData;
use crate::database_replica::availability::Availability;
use crate::database_replica::pinned::{WriterPinnedClient, writer_wrapper};
use crate::database_replica::stores::RoutedStores;
use crate::key_hash::KeyHash;
use crate::key_repository::VerificationTokenRepository;
use crate::key_repository::table::{RawTokenRow, TOKEN_TABLE_ATTRIBUTE};
use crate::postgres_store::session::PostgresStore;
use crate::postgres_store::table_client::StoreTableClient;

const TOKEN: &str = "hashed-routed-key";

fn routed_over(case: &ReplicaCase) -> RoutedStores {
    RoutedStores {
        writer: Arc::new(PostgresStore {
            pool: Some(case.writer.pool.clone()),
        }),
        reader: Arc::new(PostgresStore {
            pool: Some(case.reader.pool.clone()),
        }),
        availability: Arc::new(Availability::default()),
    }
}

async fn notes(store: &PostgresStore) -> Vec<String> {
    let client = store.session().await.unwrap();
    let rows = client
        .query("SELECT note FROM replica_rows ORDER BY note", &[])
        .await
        .unwrap();
    rows.iter().map(|row| row.get::<_, String>(0)).collect()
}

fn repository(stores: &RoutedStores) -> PrismaTableRepository<'_, GuardrailsTable> {
    PrismaTableRepository::new(
        Some(stores.client()),
        redis_config_change_publisher(None),
        GuardrailsTable,
    )
}

async fn seed_token(case: &ReplicaCase) {
    for (seeded, alias) in [(&case.writer, "writer"), (&case.reader, "reader")] {
        let client = seeded.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO \"LiteLLM_VerificationToken\" (token, key_alias) VALUES ($1, $2)",
                &[&TOKEN, &alias],
            )
            .await
            .unwrap();
    }
}

async fn token_alias(database: WriterPinnedClient<'_, StoreTableClient<'_>>) -> JsonData {
    let repository = VerificationTokenRepository {
        database: Some(database),
    };
    let found = repository
        .table()
        .unwrap()
        .find_unique(&KeyHash::from(TOKEN))
        .await
        .unwrap();
    let Some(RawTokenRow(JsonData::Object(fields))) = found else {
        panic!("the token row is a JSON object");
    };
    fields.get("key_alias").cloned().unwrap()
}

async fn close(case: ReplicaCase) {
    close_case(case.writer).await;
    close_case(case.reader).await;
}

#[tokio::test]
async fn routed_client_reads_the_reader_until_it_is_marked_unavailable() {
    let case = replica_case("writer", "reader").await;
    let stores = routed_over(&case);
    let routed = repository(&stores);
    assert_eq!(notes(routed.access().unwrap().read).await, ["reader"]);
    assert_eq!(notes(routed.access().unwrap().write).await, ["writer"]);
    let pinned = repository(&stores).with_writer();
    assert_eq!(notes(pinned.access().unwrap().read).await, ["writer"]);
    let clone = stores.clone();
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = repository(&clone);
    assert_eq!(notes(degraded.access().unwrap().read).await, ["writer"]);
    close(case).await;
}

#[tokio::test]
async fn routed_read_target_follows_the_shared_flag() {
    let case = replica_case("writer", "reader").await;
    let stores = routed_over(&case);
    assert_eq!(notes(stores.read_target()).await, ["reader"]);
    let clone = stores.clone();
    clone
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    assert_eq!(notes(stores.read_target()).await, ["writer"]);
    clone
        .availability
        .reader_unavailable
        .store(false, Ordering::SeqCst);
    assert_eq!(notes(stores.read_target()).await, ["reader"]);
    let only = RoutedStores::writer_only(Arc::clone(&stores.writer));
    assert!(Arc::ptr_eq(&only.reader, &only.writer));
    assert!(!Arc::ptr_eq(&only.availability, &stores.availability));
    assert_eq!(notes(only.read_target()).await, ["writer"]);
    close(case).await;
}

#[tokio::test]
async fn routed_routing_keeps_use_writer_reads_on_the_writer() {
    let case = replica_case("writer", "reader").await;
    seed_token(&case).await;
    let stores = routed_over(&case);
    let routing = stores.routing(&[TOKEN_TABLE_ATTRIBUTE]);
    assert!(routing.reader_url.is_none());
    let reader = JsonData::String("reader".to_owned());
    let writer = JsonData::String("writer".to_owned());
    assert_eq!(
        token_alias(WriterPinnedClient::Routed(&routing)).await,
        reader
    );
    let pinned = writer_wrapper(WriterPinnedClient::Routed(&routing));
    assert_eq!(
        token_alias(WriterPinnedClient::Writer(pinned)).await,
        writer
    );
    stores
        .availability
        .writer_unavailable
        .store(true, Ordering::SeqCst);
    stores
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = stores.routing(&[TOKEN_TABLE_ATTRIBUTE]);
    assert!(
        degraded
            .availability
            .writer_unavailable
            .load(Ordering::SeqCst)
    );
    assert_eq!(
        token_alias(WriterPinnedClient::Routed(&degraded)).await,
        writer
    );
    assert!(
        !routing
            .availability
            .reader_unavailable
            .load(Ordering::SeqCst)
    );
    close(case).await;
}
