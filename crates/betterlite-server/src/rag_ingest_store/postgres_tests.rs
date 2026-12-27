#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::auth_key_lookup::KeyIdentity;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_rag::bedrock_ingestion::client::clock::SystemClock;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::{Config, NoTls};

use crate::api::vector_management_read::database::PostgresVectorDatabase;

use super::entry::{IngestedFile, UploadedFileInfo};
use super::postgres::PostgresVectorStoreRows;
use super::store::{RagIngestStore, SaveCall};

// the table LiteLLM's Prisma model declares; vs_c rows store JSON text in the JSONB columns too
const STORAGE: &str = r#"CREATE TABLE "LiteLLM_ManagedVectorStoresTable" (
    "vector_store_id" TEXT NOT NULL,
    "custom_llm_provider" TEXT NOT NULL,
    "vector_store_name" TEXT,
    "vector_store_description" TEXT,
    "vector_store_metadata" JSONB,
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "updated_at" TIMESTAMP(3) NOT NULL,
    "litellm_credential_name" TEXT,
    "litellm_params" JSONB,
    "team_id" TEXT,
    "user_id" TEXT,
    CONSTRAINT "LiteLLM_ManagedVectorStoresTable_pkey" PRIMARY KEY ("vector_store_id")
);"#;

const ROW_SQL: &str = r#"SELECT (vector_store_metadata #>> '{}'), (litellm_params #>> '{}'), team_id, user_id,
    jsonb_typeof(vector_store_metadata)
    FROM "LiteLLM_ManagedVectorStoresTable" WHERE vector_store_id = $1"#;

const OPTIONS: &str = r#"{"vector_store": {
    "custom_llm_provider": "bedrock",
    "vector_store_id": "vs-request",
    "embedding_model": "amazon.titan-embed-text-v2:0",
    "api_key": "sk-live-secret"
}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn provisioned() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["rag-ingest-store-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![STORAGE.to_owned()])
            .resolve()
            .await
            .unwrap();
    let config: Config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, pool)
}

fn key_identity() -> KeyIdentity {
    KeyIdentity {
        key_name: None,
        user_id: Some("user_a".to_owned()),
        team_id: Some("team_a".to_owned()),
        team_alias: None,
        user_role: None,
        is_session_token: false,
    }
}

fn ingest_store(pool: &Pool) -> RagIngestStore {
    RagIngestStore {
        rows: Arc::new(PostgresVectorStoreRows {
            database: PostgresVectorDatabase {
                stores: RoutedStores::writer_only(Arc::new(PostgresStore {
                    pool: Some(pool.clone()),
                })),
            },
        }),
        clock: Arc::new(SystemClock),
    }
}

async fn save_file(
    store: &RagIngestStore,
    options: &JsonObject,
    identity: &KeyIdentity,
    file_id: &str,
    filename: &str,
) {
    let ingested = IngestedFile {
        file_id: Some(file_id.to_owned()),
        vector_store_id: Some("vs-row".to_owned()),
    };
    let upload = UploadedFileInfo {
        filename: filename.to_owned(),
        size: 12,
        content_type: "application/pdf".to_owned(),
    };
    store
        .save(SaveCall {
            ingested: &ingested,
            options,
            auth: identity,
            file: Some(&upload),
            file_url: None,
            store_is_managed: false,
        })
        .await;
}

fn filenames(metadata: &JsonObject) -> Vec<Option<Json>> {
    let Some(Json::List(files)) = metadata.get("ingested_files") else {
        panic!("ingested_files is an array");
    };
    files
        .iter()
        .map(|file| match file {
            Json::Object(fields) => fields.get("filename").cloned(),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .collect()
}

fn assert_stored_params(params: &JsonObject) {
    assert_eq!(
        params.get("api_key"),
        Some(&Json::Text("sk-live-secret".to_owned()))
    );
    assert_eq!(
        params.get("embedding_model"),
        Some(&Json::Text("amazon.titan-embed-text-v2:0".to_owned()))
    );
    assert!(!params.contains_key("custom_llm_provider"));
    assert!(!params.contains_key("vector_store_id"));
}

async fn stored_row(
    pool: &Pool,
) -> (
    JsonObject,
    JsonObject,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let client = pool.get().await.unwrap();
    let row = client
        .query_one(ROW_SQL, &[&"vs-row"])
        .await
        .expect("the first save created the row");
    let metadata_text: String = row.get(0);
    let params_text: String = row.get(1);
    let team_id: Option<String> = row.get(2);
    let user_id: Option<String> = row.get(3);
    let metadata_kind: Option<String> = row.get(4);
    drop(client);
    let metadata = serde_json::from_str::<JsonObject>(&metadata_text).unwrap();
    let params = serde_json::from_str::<JsonObject>(&params_text).unwrap();
    (metadata, params, team_id, user_id, metadata_kind)
}

#[tokio::test]
async fn postgres_roundtrip() {
    let (fixture, pool) = provisioned().await;
    let store = ingest_store(&pool);
    let options = serde_json::from_str::<JsonObject>(OPTIONS).unwrap();
    let identity = key_identity();
    save_file(&store, &options, &identity, "file-1", "first.pdf").await;
    save_file(&store, &options, &identity, "file-2", "second.pdf").await;
    save_file(&store, &options, &identity, "file-3", "third.pdf").await;
    let (metadata, params, team_id, user_id, metadata_kind) = stored_row(&pool).await;
    // both writes store the metadata text as a JSON string inside the JSONB column, as LiteLLM does
    assert_eq!(metadata_kind.as_deref(), Some("string"));
    assert_eq!(
        filenames(&metadata),
        vec![
            Some(Json::Text("first.pdf".to_owned())),
            Some(Json::Text("second.pdf".to_owned())),
            Some(Json::Text("third.pdf".to_owned())),
        ]
    );
    assert_stored_params(&params);
    assert_eq!(team_id.as_deref(), Some("team_a"));
    assert_eq!(user_id.as_deref(), Some("user_a"));
    pool.close();
    fixture.close_async().await.unwrap();
}
