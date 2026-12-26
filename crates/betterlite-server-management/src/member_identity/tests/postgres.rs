use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::Member;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::populate::populate_member_identity;
use crate::member_identity::provisioning::existing_member_user_ids;
use crate::member_identity::tables::PostgresMemberIdentity;

use super::support::member;

const INSERT_USER: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, ARRAY[]::TEXT[])"#;
const MISMATCH: &str =
    "user_email 'a@example.com' and user_id 'u2' do not belong to the same user.";
const DUPLICATE: &str =
    "Multiple users found with email 'dup@example.com'. Please use 'user_id' instead.";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pub(super) pool: Pool,
    stores: RoutedStores,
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
        let stores = RoutedStores::writer_only(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }));
        Self {
            fixture,
            pool,
            stores,
        }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    const fn identity(&self) -> PostgresMemberIdentity<'_> {
        PostgresMemberIdentity {
            stores: &self.stores,
        }
    }

    async fn seed_user(&self, user_id: &str, user_email: Option<&str>) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(INSERT_USER, &[&user_id, &user_email])
            .await
            .unwrap();
    }
}

// one database per call: seed the rows, resolve the member against them, and close before returning
async fn run(
    seeded: &[(&str, Option<&str>)],
    supplied: &Member,
) -> Result<Member, MemberIdentityError> {
    let harness = Harness::open().await;
    for &(user_id, user_email) in seeded {
        harness.seed_user(user_id, user_email).await;
    }
    let resolved = populate_member_identity(supplied, &harness.identity()).await;
    harness.close().await;
    resolved
}

fn assert_identity(populated: &Member, user_id: Option<&str>, user_email: Option<&str>) {
    assert_eq!(populated.base.user_id.as_deref(), user_id);
    assert_eq!(populated.base.user_email.as_deref(), user_email);
}

pub(super) async fn both_identity_unknown() {
    let supplied = member(Some("u9"), Some("missing@example.com"));
    let seeded = [("u1", Some("known@example.com"))];
    assert_eq!(run(&seeded, &supplied).await.unwrap(), supplied);
}

pub(super) async fn both_identity_match() {
    let supplied = member(Some("u1"), Some("a@example.com"));
    let seeded = [("u1", Some("a@example.com"))];
    assert_eq!(run(&seeded, &supplied).await.unwrap(), supplied);
}

pub(super) async fn both_identity_mismatch() {
    let supplied = member(Some("u2"), Some("a@example.com"));
    let seeded = [("u1", Some("a@example.com"))];
    let error = run(&seeded, &supplied).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(error.to_string(), MISMATCH);
}

pub(super) async fn duplicate_email_400() {
    let seeded = [
        ("u1", Some("dup@example.com")),
        ("u2", Some("dup@example.com")),
    ];
    let both = member(Some("u1"), Some("dup@example.com"));
    let email_only = member(None, Some("dup@example.com"));
    assert_eq!(
        run(&seeded, &both).await.unwrap_err().to_string(),
        DUPLICATE
    );
    assert_eq!(
        run(&seeded, &email_only).await.unwrap_err().to_string(),
        DUPLICATE
    );
}

pub(super) async fn email_exact_match() {
    let supplied = member(None, Some("a@example.com"));
    let seeded = [("u1", Some("a@example.com"))];
    let populated = run(&seeded, &supplied).await.unwrap();
    assert_identity(&populated, Some("u1"), Some("a@example.com"));
}

pub(super) async fn email_insensitive_first_match() {
    let supplied = member(None, Some("mixed@example.com"));
    let seeded = [("u1", Some("Mixed@Example.com"))];
    let populated = run(&seeded, &supplied).await.unwrap();
    assert_identity(&populated, Some("u1"), Some("mixed@example.com"));
}

pub(super) async fn email_unknown_unchanged() {
    let supplied = member(None, Some("nobody@example.com"));
    let seeded = [("u1", Some("a@example.com"))];
    assert_eq!(run(&seeded, &supplied).await.unwrap(), supplied);
}

pub(super) async fn id_fills_email() {
    let supplied = member(Some("u1"), None);
    let seeded = [("u1", Some("a@example.com"))];
    let populated = run(&seeded, &supplied).await.unwrap();
    assert_identity(&populated, Some("u1"), Some("a@example.com"));
}

pub(super) async fn id_unknown_unchanged() {
    let supplied = member(Some("u9"), None);
    assert_eq!(run(&[], &supplied).await.unwrap(), supplied);
}

pub(super) async fn ids_resolved_from_postgres() {
    let harness = Harness::open().await;
    harness.seed_user("u1", Some("a@example.com")).await;
    harness.seed_user("u2", None).await;
    let members = [member(Some("u1"), None), member(Some("u3"), None)];
    let existing = existing_member_user_ids(&members, &harness.identity())
        .await
        .unwrap();
    assert_eq!(existing, BTreeSet::from(["u1".to_owned()]));
    harness.close().await;
}
