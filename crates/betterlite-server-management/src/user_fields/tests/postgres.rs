use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::user_fields::duplicates::{
    DuplicateError, DuplicateField, PostgresDuplicateLookup, check_duplicate_user_field,
};
use crate::user_fields::projections::{PostgresUserTeams, fetch_user_team_ids};

const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, $3)"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn harness() -> (PostgresFixture, Pool, PostgresStore) {
    let url = Environment::parse_from(["user-fields-tests"])
        .url
        .filter(|url| !url.is_empty())
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config: tokio_postgres::Config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    (fixture, pool, store)
}

async fn insert_user(pool: &Pool, user_id: &str, email: &str, teams: &[&str]) {
    let team_ids: Vec<String> = teams.iter().map(|team| (*team).to_owned()).collect();
    let client = pool.get().await.unwrap();
    client
        .execute(INSERT_USER, &[&user_id, &email, &team_ids])
        .await
        .unwrap();
}

#[tokio::test]
async fn duplicate_email_casefold() {
    let (_fixture, pool, store) = harness().await;
    insert_user(&pool, "user-1", "Alice@Example.COM", &[]).await;
    let lookup = PostgresDuplicateLookup { store: &store };

    let failure = check_duplicate_user_field(
        Some(&lookup),
        DuplicateField::Email,
        Some("alice@example.com  "),
    )
    .await
    .unwrap_err();
    assert_eq!(
        failure.to_string(),
        "User with email Alice@Example.COM already exists"
    );

    check_duplicate_user_field(
        Some(&lookup),
        DuplicateField::Email,
        Some("bob@example.com"),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn duplicate_id_case_sensitive() {
    let (_fixture, pool, store) = harness().await;
    insert_user(&pool, "User-One", "one@example.com", &[]).await;
    let lookup = PostgresDuplicateLookup { store: &store };

    check_duplicate_user_field(Some(&lookup), DuplicateField::Id, Some("user-one"))
        .await
        .unwrap();

    let failure = check_duplicate_user_field(Some(&lookup), DuplicateField::Id, Some("User-One"))
        .await
        .unwrap_err();
    match &failure {
        DuplicateError::Conflict(conflict) => {
            assert_eq!(conflict.label, "id");
            assert_eq!(conflict.existing, "User-One");
        }
        other @ (DuplicateError::DatabaseNotConnected | DuplicateError::Lookup(_)) => {
            panic!("expected a conflict, found {other:?}")
        }
    }
}

#[tokio::test]
async fn fetch_user_team_ids_reads_the_row() {
    let (_fixture, pool, store) = harness().await;
    insert_user(&pool, "user-1", "one@example.com", &["team-a", "team-b"]).await;
    insert_user(&pool, "user-2", "two@example.com", &[]).await;
    let lookup = PostgresUserTeams { store: &store };

    assert_eq!(
        fetch_user_team_ids(&lookup, "user-1").await.unwrap(),
        vec!["team-a".to_owned(), "team-b".to_owned()]
    );
    assert!(
        fetch_user_team_ids(&lookup, "user-2")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        fetch_user_team_ids(&lookup, "missing-user")
            .await
            .unwrap()
            .is_empty()
    );
}
