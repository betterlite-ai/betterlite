#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::NaiveDateTime;

use super::postgres_support::TestDatabase;
use crate::access_group_read::database::{AccessGroupReadDatabase as _, PostgresAccessGroupRead};
use crate::access_group_read::names::PostgresDisplayNameStore;
use crate::management_display_names::{DisplayNameError, DisplayNameStore as _};

#[tokio::test]
async fn postgres_list_reads_newest_first() {
    let database = TestDatabase::start().await;
    let older = NaiveDateTime::parse_from_str("2020-01-01T00:00:00", "%Y-%m-%dT%H:%M:%S")
        .expect("the older timestamp parses");
    let newer = NaiveDateTime::parse_from_str("2021-01-01T00:00:00", "%Y-%m-%dT%H:%M:%S")
        .expect("the newer timestamp parses");
    database
        .execute(
            r#"INSERT INTO "LiteLLM_AccessGroupTable" ("access_group_id", "access_group_name", "created_at") VALUES ($1, $2, $3), ($4, $5, $6)"#,
            &[&"older", &"Older", &older, &"newer", &"Newer", &newer],
        )
        .await;
    let store = Arc::new(PostgresStore {
        pool: Some(database.pool.clone()),
    });
    let records = PostgresAccessGroupRead { store }
        .list_newest_first()
        .await
        .expect("the stored rows read");
    let ids: Vec<&str> = records
        .iter()
        .map(|record| record.access_group_id.as_str())
        .collect();
    assert_eq!(ids, vec!["newer", "older"]);
    database.close().await;
}

#[tokio::test]
async fn postgres_display_names_query_the_store() {
    let database = TestDatabase::start().await;
    let store = Arc::new(PostgresStore {
        pool: Some(database.pool.clone()),
    });
    let names = PostgresDisplayNameStore {
        store: Some(store),
        availability: Availability::default(),
    };
    let found = names
        .key_names(BTreeSet::from(["missing".to_owned()]))
        .await
        .expect("the key batch reads the store");
    assert!(found.is_empty());
    let absent = PostgresDisplayNameStore {
        store: None,
        availability: Availability::default(),
    };
    let error = absent
        .key_names(BTreeSet::from(["missing".to_owned()]))
        .await
        .expect_err("a batch without a database handle is an error");
    assert!(matches!(
        error,
        DisplayNameError::Database(DbError::NoDbConnected)
    ));
    database.close().await;
}
