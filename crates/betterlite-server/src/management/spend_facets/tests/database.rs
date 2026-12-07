use std::sync::Arc;

use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::window;
use crate::management::spend_facets::query::Column;
use crate::management::spend_facets::scope::Visibility;
use crate::management::spend_facets::store::{FacetQuery, FacetStore as _, PostgresFacetStore};

// the window edge row and the rows of another team prove the date bound and the scope predicate
const SEED: &str = r#"INSERT INTO "LiteLLM_SpendLogs" ("request_id", "call_type", "startTime", "endTime", "user", "team_id", "end_user") VALUES
('r-1', 'completion', '2026-07-23 10:00:00', '2026-07-23 10:00:01', 'alice', 'team-a', 'eu-1'),
('r-2', 'completion', '2026-07-23 11:00:00', '2026-07-23 11:00:01', 'bob', 'team-b', 'eu-2'),
('r-3', 'completion', '2026-07-23 12:00:00', '2026-07-23 12:00:01', 'alice', 'team-b', 'eu-1'),
('r-4', 'completion', '2026-07-23 13:00:00', '2026-07-23 13:00:01', 'carol', 'team-c', 'eu-3'),
('r-5', 'completion', '2026-07-22 23:59:59', '2026-07-23 00:00:00', 'dave', 'team-a', 'eu-4')"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn facet_database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["spend-facet-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalogs open");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the test database is provisioned");
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the pool builds");
    pool.get()
        .await
        .expect("a pooled client")
        .batch_execute(SEED)
        .await
        .expect("the seeded rows");
    (fixture, pool)
}

fn facet(column: Column, visibility: Visibility) -> FacetQuery {
    FacetQuery {
        column,
        window: window(),
        pattern: None,
        visibility,
        page: 1,
        page_size: 50,
    }
}

#[tokio::test]
async fn the_store_reads_distinct_visible_values_from_the_bounded_scan() {
    let (fixture, pool) = facet_database().await;
    let store = PostgresFacetStore {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };
    let values = store
        .facet_values(&facet(Column::User, Visibility::Unrestricted))
        .await
        .expect("the facet rows");
    assert_eq!(
        values,
        vec!["alice".to_owned(), "bob".to_owned(), "carol".to_owned()]
    );
    let scoped = Visibility::Restricted {
        user_id: Some("alice".to_owned()),
        team_ids: vec!["team-c".to_owned()],
    };
    let scoped_values = store
        .facet_values(&facet(Column::User, scoped))
        .await
        .expect("the scoped facet rows");
    assert_eq!(scoped_values, vec!["alice".to_owned(), "carol".to_owned()]);
    let end_user_values = store
        .facet_values(&facet(Column::EndUser, Visibility::Unrestricted))
        .await
        .expect("the end-user facet rows");
    assert_eq!(
        end_user_values,
        vec!["eu-1".to_owned(), "eu-2".to_owned(), "eu-3".to_owned()]
    );
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
