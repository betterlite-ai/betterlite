#![cfg(test)]

use std::collections::BTreeSet;

use tokio_postgres::error::SqlState;

use super::template_name;
use crate::connection::PostgresFixture;
use crate::error::FixtureError;
use crate::seed::FixtureSeed;
use crate::seed_sql::schema_statements;
use crate::tests::{configured_fixture, connect_client, fixture_scalar, postgres_url};

#[tokio::test]
async fn concurrent_fixtures_clone_one_published_template() {
    let admin_url = postgres_url();
    let seed = FixtureSeed::default();
    let provision = || async {
        let fixture = configured_fixture(&admin_url, &seed).await;
        let insert = r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('member') RETURNING current_database()"#;
        let database = fixture_scalar::<String>(&fixture, insert).await;
        fixture.close_async().await.unwrap();
        database
    };
    // The management tests start four copies of the same schema at once in CI.
    let (first, second, third, fourth) =
        tokio::join!(provision(), provision(), provision(), provision());
    assert_eq!(BTreeSet::from([first, second, third, fourth]).len(), 4);
    let (name, _) = template_name(&schema_statements(&seed).await.unwrap());
    let (admin, _driver) = connect_client(&admin_url).await;
    let row = admin
        .query_one(
            "SELECT datistemplate, datallowconn FROM pg_database WHERE datname = $1",
            &[&name],
        )
        .await
        .unwrap();
    assert!(row.get::<_, bool>(0));
    assert!(!row.get::<_, bool>(1));
}

#[tokio::test]
async fn failed_template_setup_returns_the_original_database_error() {
    let admin_url = postgres_url();
    // A failing schema can never be cached, even when other tests already published the baseline.
    let statements = vec!["SELECT 1 / 0".to_owned()];
    let error = PostgresFixture::provision_with_statements(Some(&admin_url), statements)
        .resolve()
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        FixtureError::Database(source) if source.code() == Some(&SqlState::DIVISION_BY_ZERO)
    ));
}
