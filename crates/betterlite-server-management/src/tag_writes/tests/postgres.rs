use std::sync::Arc;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::support::{Fake, json, request};
use crate::tag_writes::ports::TagStore as _;
use crate::tag_writes::postgres::PostgresTagStore;
use crate::tag_writes::service::TagWriteService;

const SEED_BUDGET: &str = "INSERT INTO \"LiteLLM_BudgetTable\" (\"budget_id\", \"max_budget\", \"created_by\", \"updated_by\") VALUES ('tag-budget', 10, 'seed', 'seed')";
const SEED_TAG: &str = "INSERT INTO \"LiteLLM_TagTable\" (\"tag_name\", \"description\", \"models\", \"model_info\", \"spend\", \"budget_id\", \"created_by\") VALUES ('alpha', 'old', ARRAY['old-model'], '\"{}\"'::jsonb, 0, 'tag-budget', 'seed')";
const SEED_MODEL: &str = "INSERT INTO \"LiteLLM_ProxyModelTable\" (\"model_id\", \"model_name\", \"litellm_params\", \"created_by\", \"updated_by\") VALUES ('deployment-1', 'tag-model', '\"{\\\"api_key\\\":\\\"encrypted-key\\\",\\\"model\\\":\\\"openai/gpt-4o\\\",\\\"tags\\\":[\\\"keep\\\"]}\"'::jsonb, 'seed', 'seed')";
const READ_TAG: &str = "SELECT \"description\", \"models\", \"model_info\"::text, \"budget_id\", \"created_by\" FROM \"LiteLLM_TagTable\" WHERE \"tag_name\" = 'alpha'";
const READ_MODEL_PARAMS: &str = "SELECT \"litellm_params\"::text FROM \"LiteLLM_ProxyModelTable\" WHERE \"model_id\" = 'deployment-1'";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    store: Arc<PostgresStore>,
    fixture: PostgresFixture,
}

impl Database {
    async fn provision() -> Self {
        let url = Environment::parse_from(["tag-writes-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let target = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(target, NoTls))
            .max_size(4)
            .build()
            .expect("the database pool");
        Self {
            store: Arc::new(PostgresStore { pool: Some(pool) }),
            fixture,
        }
    }

    async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    async fn close(self) {
        let Self { store, fixture } = self;
        if let Some(pool) = store.pool.as_ref() {
            pool.close();
        }
        fixture.close_async().await.unwrap();
    }
}

fn writer<'shared>(
    store: &'shared PostgresTagStore,
    fake: &'shared Fake,
) -> TagWriteService<'shared> {
    TagWriteService {
        store: Some(store),
        cache: fake,
        deployments: fake,
        budget: fake,
        router_configured: true,
    }
}

#[tokio::test]
async fn create_keeps_the_tag_after_the_deployment_write_fails() {
    let database = Database::provision().await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    let error = writer(&store, &fake)
        .create(
            &request(r#"{"name":"alpha","description":"kept","models":["tag-model"]}"#),
            Some("writer"),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.detail(),
        "500: 404: Model deployment-1 not found in database"
    );
    let client = database.store.session().await.unwrap();
    let row = client.query_one(READ_TAG, &[]).await.unwrap();
    let description: Option<String> = row.get(0);
    let models: Option<Vec<String>> = row.get(1);
    let model_info: String = row.get(2);
    let budget_id: Option<String> = row.get(3);
    let created_by: Option<String> = row.get(4);
    assert_eq!(description.as_deref(), Some("kept"));
    assert_eq!(models, Some(vec![String::from("tag-model")]));
    assert_eq!(json(&model_info), JsonData::String(String::from("{}")));
    assert_eq!(budget_id, None);
    assert_eq!(created_by.as_deref(), Some("writer"));
    database.close().await;
}

#[tokio::test]
async fn create_attaches_the_tag_to_the_stored_deployment() {
    let database = Database::provision().await;
    database.execute(SEED_MODEL).await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let fake = Fake::new();
    fake.with_deployment("tag-model", &["deployment-1"]);
    let response = writer(&store, &fake)
        .create(
            &request(r#"{"name":"alpha","models":["tag-model"]}"#),
            Some("writer"),
        )
        .await
        .unwrap();
    assert_eq!(response.tag.name, "alpha");
    let client = database.store.session().await.unwrap();
    let row = client.query_one(READ_MODEL_PARAMS, &[]).await.unwrap();
    let params: String = row.get(0);
    let JsonData::String(text) = json(&params) else {
        panic!("the stored litellm_params is a JSON string");
    };
    let JsonData::Object(parsed) = json(&text) else {
        panic!("the stored litellm_params text is an object");
    };
    assert_eq!(
        parsed.get("api_key"),
        Some(&JsonData::String(String::from("encrypted-key")))
    );
    assert_eq!(
        parsed.get("model"),
        Some(&JsonData::String(String::from("openai/gpt-4o")))
    );
    assert_eq!(parsed.get("tags"), Some(&json(r#"["keep","alpha"]"#)));
    database.close().await;
}

#[tokio::test]
async fn delete_keeps_the_budget_and_the_deployment_tags() {
    let database = Database::provision().await;
    database.execute(SEED_BUDGET).await;
    database.execute(SEED_TAG).await;
    database.execute(SEED_MODEL).await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let fake = Fake::new();
    let response = writer(&store, &fake).delete("alpha").await.unwrap();
    assert_eq!(response.message, "Tag alpha deleted successfully");
    let client = database.store.session().await.unwrap();
    let tag = client
        .query_opt(
            "SELECT \"tag_name\" FROM \"LiteLLM_TagTable\" WHERE \"tag_name\" = 'alpha'",
            &[],
        )
        .await
        .unwrap();
    assert!(tag.is_none());
    let budget = client
        .query_opt(
            "SELECT \"budget_id\" FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = 'tag-budget'",
            &[],
        )
        .await
        .unwrap();
    assert!(budget.is_some());
    let row = client.query_one(READ_MODEL_PARAMS, &[]).await.unwrap();
    let params: String = row.get(0);
    let JsonData::String(text) = json(&params) else {
        panic!("the stored litellm_params is a JSON string");
    };
    let JsonData::Object(parsed) = json(&text) else {
        panic!("the stored litellm_params text is an object");
    };
    assert_eq!(parsed.get("tags"), Some(&json(r#"["keep"]"#)));
    database.close().await;
}

#[tokio::test]
async fn update_replaces_fields_and_keeps_the_budget() {
    let database = Database::provision().await;
    database.execute(SEED_BUDGET).await;
    database.execute(SEED_TAG).await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let fake = Fake::new();
    fake.with_budget("tag-budget");
    let response = writer(&store, &fake)
        .update(&request(r#"{"name":"alpha"}"#))
        .await
        .unwrap();
    assert_eq!(response.tag.description, None);
    assert_eq!(response.tag.models, Some(Vec::new()));
    let client = database.store.session().await.unwrap();
    let row = client.query_one(READ_TAG, &[]).await.unwrap();
    let description: Option<String> = row.get(0);
    let models: Option<Vec<String>> = row.get(1);
    let budget_id: Option<String> = row.get(3);
    assert_eq!(description, None);
    assert_eq!(models, Some(Vec::new()));
    assert_eq!(budget_id.as_deref(), Some("tag-budget"));
    database.close().await;
}

#[tokio::test]
async fn update_drops_a_budget_the_handoff_removed() {
    let database = Database::provision().await;
    database.execute(SEED_BUDGET).await;
    database.execute(SEED_TAG).await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let fake = Fake::new();
    writer(&store, &fake)
        .update(&request(r#"{"name":"alpha","budget_id":null}"#))
        .await
        .unwrap();
    let client = database.store.session().await.unwrap();
    let row = client.query_one(READ_TAG, &[]).await.unwrap();
    let budget_id: Option<String> = row.get(3);
    assert_eq!(budget_id, None);
    database.close().await;
}

// _get_model_names reads the stored name for an id, which the tag row keeps under that id.
#[tokio::test]
async fn model_names_reads_the_stored_name() {
    let database = Database::provision().await;
    database.execute(SEED_MODEL).await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    let names = store
        .model_names(&[String::from("deployment-1")])
        .await
        .unwrap();
    assert_eq!(names.len(), 1);
    assert_eq!(
        names.get("deployment-1").map(String::as_str),
        Some("tag-model")
    );
    database.close().await;
}

#[tokio::test]
async fn delete_tag_answers_false_for_a_missing_name() {
    let database = Database::provision().await;
    let store = PostgresTagStore {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    assert!(!store.delete_tag("missing-tag").await.unwrap());
    database.close().await;
}
