use std::str::from_utf8;
use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::schema_policy_resources::ADD_CLAUDE_CODE_PLUGIN_TABLE;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use super::super::store::{
    ClaudePluginAccessStore as _, PostgresPluginAccessStore, StoredMarketplacePlugin,
};
use super::{ALL_FILTER, ENABLED_FILTER, granted_filter};

const INSERT_ROW: &str = r#"INSERT INTO "LiteLLM_ClaudeCodePluginTable" (id, name, version, description, manifest_json, enabled) VALUES ($1, $2, $3, $4, $5, $6)"#;

const ALPHA_MANIFEST: &str = r#"{"source":{"source":"github","repo":"org/alpha"}}"#;
const GAMMA_MANIFEST: &str = r#"{"source":{"source":"url","url":"https://example.com/gamma.git"}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Seed {
    id: &'static str,
    name: &'static str,
    version: Option<&'static str>,
    description: Option<&'static str>,
    manifest: Option<&'static str>,
    enabled: bool,
}

fn seeds() -> [Seed; 3] {
    [
        Seed {
            id: "plugin-access-alpha",
            name: "store-alpha",
            version: Some("1.2.0"),
            description: Some("Public plugin"),
            manifest: Some(ALPHA_MANIFEST),
            enabled: true,
        },
        Seed {
            id: "plugin-access-beta",
            name: "store-beta",
            version: None,
            description: None,
            manifest: None,
            enabled: false,
        },
        Seed {
            id: "plugin-access-gamma",
            name: "store-gamma",
            version: None,
            description: None,
            manifest: Some(GAMMA_MANIFEST),
            enabled: false,
        },
    ]
}

fn expected_rows() -> Vec<StoredMarketplacePlugin> {
    vec![
        StoredMarketplacePlugin {
            name: "store-alpha".to_owned(),
            version: Some("1.2.0".to_owned()),
            description: Some("Public plugin".to_owned()),
            manifest_json: Some(ALPHA_MANIFEST.to_owned()),
            enabled: true,
        },
        StoredMarketplacePlugin {
            name: "store-beta".to_owned(),
            version: None,
            description: None,
            manifest_json: None,
            enabled: false,
        },
        StoredMarketplacePlugin {
            name: "store-gamma".to_owned(),
            version: None,
            description: None,
            manifest_json: Some(GAMMA_MANIFEST.to_owned()),
            enabled: false,
        },
    ]
}

async fn insert(pool: &Pool, seed: &Seed) {
    let client = pool.get().await.expect("the pooled client");
    let parameters: [&(dyn ToSql + Sync); 6] = [
        &seed.id,
        &seed.name,
        &seed.version,
        &seed.description,
        &seed.manifest,
        &seed.enabled,
    ];
    client
        .execute(INSERT_ROW, &parameters)
        .await
        .expect("the seeded row");
    drop(client);
}

async fn database() -> (PostgresFixture, Pool, PostgresPluginAccessStore) {
    let migration = from_utf8(ADD_CLAUDE_CODE_PLUGIN_TABLE.bytes)
        .expect("the plugin table migration is UTF-8")
        .to_owned();
    let url = Environment::parse_from(["claude-plugin-access-store-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![migration])
        .resolve()
        .await
        .expect("the postgres fixture");
    let config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the fixture URL parses");
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .expect("the postgres pool");
    let writer = Arc::new(PostgresStore {
        pool: Some(pool.clone()),
    });
    let stores = RoutedStores::writer_only(writer);
    (fixture, pool, PostgresPluginAccessStore { stores })
}

fn sorted_names(rows: &[StoredMarketplacePlugin]) -> Vec<String> {
    let mut names: Vec<String> = rows.iter().map(|row| row.name.clone()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn store_lists_what_each_filter_allows() {
    let (fixture, pool, store) = database().await;
    let [alpha, beta, gamma] = seeds();
    insert(&pool, &alpha).await;
    insert(&pool, &beta).await;
    insert(&pool, &gamma).await;
    let mut all = store.list(&ALL_FILTER).await.expect("the plugin rows");
    all.sort_by_key(|row| row.name.clone());
    assert_eq!(all, expected_rows());
    let enabled = store.list(&ENABLED_FILTER).await.expect("the enabled rows");
    assert_eq!(sorted_names(&enabled), vec!["store-alpha"]);
    let granted = store
        .list(&granted_filter(&["store-gamma"]))
        .await
        .expect("the granted rows");
    assert_eq!(sorted_names(&granted), vec!["store-alpha", "store-gamma"]);
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
