use super::super::{
    BannerState, router,
    store::{BannerStore as _, DatabaseBannerStore},
};
use super::support::{Fake, send};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{
    database_replica::availability::Availability, postgres_store::session::PostgresStore,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use tokio_postgres::NoTls;
use uuid::Uuid;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[rstest]
#[case::accepted(false)]
#[case::rejected(true)]
#[tokio::test]
async fn save_precedes_audit_and_failure_submits_nothing(#[case] reject_audit: bool) {
    let url = Environment::parse_from(["banner-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![r#"CREATE TABLE "LiteLLM_UISettings" (id TEXT PRIMARY KEY, ui_settings JSONB, updated_at TIMESTAMPTZ DEFAULT now())"#.to_owned()]).resolve().await.unwrap();
    let pool = Pool::builder(Manager::new(
        fixture.options.url.expose_secret().parse().unwrap(),
        NoTls,
    ))
    .max_size(1)
    .build()
    .unwrap();
    let store = Arc::new(PostgresStore { pool: Some(pool) });
    let adapter = Arc::new(DatabaseBannerStore {
        store: Arc::clone(&store),
        availability: Arc::new(Availability::default()),
        publish: redis_config_change_publisher(None),
    });
    assert_eq!(adapter.read().await.unwrap(), None);
    let audit = Arc::new(Fake {
        reject_audit,
        raw: std::sync::Mutex::new(None),
        records: std::sync::Mutex::new(Vec::new()),
        fail_save: false,
    });
    let state = BannerState {
        store: Some(Arc::<DatabaseBannerStore>::clone(&adapter)),
        audit: Arc::<Fake>::clone(&audit),
        revision: Arc::new(Uuid::new_v4),
    };
    let (status, body) = send(
        router(state.clone()),
        "/update/user_banner",
        Some(r#"{"message":"saved"}"#),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(status.as_u16(), 200);
    let raw = adapter.read().await.unwrap().unwrap();
    let inner: String = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        serde_json::from_str::<JsonValue>(&inner).unwrap(),
        body["banner"]
    );
    assert_eq!(audit.records.lock().unwrap().len(), 1);
    store
        .session()
        .await
        .unwrap()
        .batch_execute(
            r#"ALTER TABLE "LiteLLM_UISettings" ADD CONSTRAINT no_updates CHECK (false) NOT VALID"#,
        )
        .await
        .unwrap();
    let failed = send(
        router(state),
        "/update/user_banner",
        Some("{}"),
        Some("platform_admin"),
    )
    .await;
    assert_eq!(failed.0.as_u16(), 500);
    assert_eq!(audit.records.lock().unwrap().len(), 1);
    assert_eq!(adapter.read().await.unwrap(), Some(raw));
    fixture.close_async().await.unwrap();
}
