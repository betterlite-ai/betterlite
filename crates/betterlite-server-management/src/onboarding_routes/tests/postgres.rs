use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, NaiveDateTime};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{Failure, Memory, now};
use crate::onboarding_routes::error::OnboardingError;
use crate::onboarding_routes::store::Accounts as _;

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_InvitationLink" (
 id TEXT PRIMARY KEY, is_accepted BOOLEAN DEFAULT false,
 accepted_at TIMESTAMP, updated_at TIMESTAMP, updated_by TEXT
);
CREATE TABLE "LiteLLM_UserTable" (
 user_id TEXT PRIMARY KEY, password TEXT, password_reset_required BOOLEAN, last_breach_check_at TIMESTAMP
);
INSERT INTO "LiteLLM_InvitationLink" (id) VALUES ('invite');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn check_link(store: &PostgresStore, accepted: bool) {
    let client = store.session().await.unwrap();
    let row = client.query_one(r#"SELECT is_accepted, accepted_at, updated_at, updated_by FROM "LiteLLM_InvitationLink""#,&[]).await.unwrap();
    assert_eq!(row.get::<_, bool>(0), accepted);
    assert_eq!(
        row.get::<_, Option<NaiveDateTime>>(1),
        accepted.then_some(now().naive_utc())
    );
    assert_eq!(row.get::<_, NaiveDateTime>(2), now().naive_utc());
    assert_eq!(row.get::<_, String>(3), "alice");
}

async fn provision() -> (PostgresFixture, Pool, PostgresStore) {
    let env = Environment::parse_from(["onboarding"]);
    let fixture = PostgresFixture::provision_with_statements(
        env.url.map(SecretString::from).as_ref(),
        vec![SCHEMA.to_owned()],
    )
    .resolve()
    .await
    .unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls)).build().unwrap();
    let store = PostgresStore {
        pool: Some(pool.clone()),
    };
    (fixture, pool, store)
}

#[tokio::test]
async fn atomic_password_claim() {
    let (fixture, pool, store) = provision().await;
    let link = Memory::new(Failure::None).link.unwrap();
    assert!(matches!(
        store.user("alice").await,
        Err(OnboardingError::NoUser)
    ));
    let missing = store.accept(&link, "hash", now).await;
    assert!(matches!(missing, Err(OnboardingError::NoUser)));
    let client = store.session().await.unwrap();
    client
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" VALUES ('alice','old',true,NOW())"#,
            &[],
        )
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        store.accept(&link, "hash", now),
        store.accept(&link, "hash", now)
    );
    let ((Ok(user), Err(OnboardingError::Used)) | (Err(OnboardingError::Used), Ok(user))) =
        (left, right)
    else {
        panic!("exactly one claim must commit");
    };
    assert_eq!(user.user_id, "alice");
    assert!(!user.password_reset_required.unwrap().0);
    assert!(user.last_breach_check_at.is_none());
    check_link(&store, true).await;
    store.release(&link, now()).await.unwrap();
    check_link(&store, false).await;
    store.release(&link, DateTime::UNIX_EPOCH).await.unwrap();
    check_link(&store, false).await;
    let stored = store.user("alice").await.unwrap();
    assert_eq!(stored.password.unwrap().expose_secret(), "hash");
    drop(client);
    pool.close();
    fixture.close_async().await.unwrap();
}
