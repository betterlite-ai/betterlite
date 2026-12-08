use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use crate::member_identity::populate::populate_member_identity;
use crate::member_identity::tables::PostgresMemberIdentity;

use super::support::member;

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, ARRAY[]::TEXT[])"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pub(super) pool: Pool,
    store: PostgresStore,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["member-identity-tests"])
            .url
            .map(SecretString::from);
        let mut task =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()]);
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    const fn identity(&self) -> PostgresMemberIdentity<'_> {
        PostgresMemberIdentity { store: &self.store }
    }

    async fn seed_user(&self, user_id: &str, user_email: Option<&str>) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(INSERT_USER, &[&user_id, &user_email])
            .await
            .unwrap();
    }
}

pub(super) async fn both_identity_unknown() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("known@example.com")).await;
    let supplied = member(Some("u9"), Some("missing@example.com"));
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated, supplied);
    harness.close().await;
}

pub(super) async fn both_identity_match() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("a@example.com")).await;
    let supplied = member(Some("u1"), Some("a@example.com"));
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated, supplied);
    harness.close().await;
}

pub(super) async fn both_identity_mismatch() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("a@example.com")).await;
    let supplied = member(Some("u2"), Some("a@example.com"));
    let error = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.to_string(),
        "user_email 'a@example.com' and user_id 'u2' do not belong to the same user."
    );
    harness.close().await;
}

pub(super) async fn duplicate_email_400() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("dup@example.com")).await;
    harness.seed_user("u2", Some("dup@example.com")).await;
    let both_supplied = member(Some("u1"), Some("dup@example.com"));
    let both_error = populate_member_identity(&both_supplied, &harness.identity())
        .await
        .unwrap_err();
    assert_eq!(both_error.status(), 400);
    assert_eq!(
        both_error.to_string(),
        "Multiple users found with email 'dup@example.com'. Please use 'user_id' instead."
    );
    let email_only = member(None, Some("dup@example.com"));
    let email_error = populate_member_identity(&email_only, &harness.identity())
        .await
        .unwrap_err();
    assert_eq!(email_error.status(), 400);
    assert_eq!(
        email_error.to_string(),
        "Multiple users found with email 'dup@example.com'. Please use 'user_id' instead."
    );
    harness.close().await;
}

pub(super) async fn email_insensitive_first_match() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("Mixed@Example.com")).await;
    let supplied = member(None, Some("mixed@example.com"));
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated.base.user_id.as_deref(), Some("u1"));
    assert_eq!(
        populated.base.user_email.as_deref(),
        Some("mixed@example.com")
    );
    harness.close().await;
}

pub(super) async fn email_unknown_unchanged() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("a@example.com")).await;
    let supplied = member(None, Some("nobody@example.com"));
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated, supplied);
    harness.close().await;
}

pub(super) async fn id_fills_email() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("a@example.com")).await;
    let supplied = member(Some("u1"), None);
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated.base.user_id.as_deref(), Some("u1"));
    assert_eq!(populated.base.user_email.as_deref(), Some("a@example.com"));
    harness.close().await;
}

pub(super) async fn id_unknown_unchanged() {
    let harness = Harness::open().await;
    let supplied = member(Some("u9"), None);
    let populated = populate_member_identity(&supplied, &harness.identity())
        .await
        .unwrap();
    assert_eq!(populated, supplied);
    harness.close().await;
}
