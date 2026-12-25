#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{Cursor, Write as _};
use std::str::from_utf8;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_http::skill_archive::build_skill_archive;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::routes::tests::router;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const INDEX: &str = "/.well-known/agent-skills/index.json";
const LEGACY: &str = "/.well-known/skills/index.json";
const ARCHIVE: &str = "/v1/skills/demo/archive";
const ENABLED: &str = "litellm_settings:\n  public_skills_index: true\n";

fn gateway(settings: &str, pool: Option<Pool>) -> Router {
    let environment = BTreeMap::from([(
        "PROXY_BASE_URL".to_owned(),
        "https://skills.example".to_owned(),
    )]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!(
        "general_settings:\n  master_key: sk-master\n{settings}"
    ))
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let mut resources = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    resources.db = pool.map(|connection| {
        Arc::new(PostgresStore {
            pool: Some(connection),
        })
    });
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(resources));
    router(Arc::new(state), Router::new(), Router::new())
}

async fn get(application: &Router, path: &str) -> Response {
    let request = Request::get(path).body(Body::empty()).unwrap();
    application.clone().oneshot(request).await.unwrap()
}

#[rstest]
#[case::index(INDEX)]
#[case::legacy(LEGACY)]
#[case::archive(ARCHIVE)]
#[tokio::test]
async fn discovery_is_off_by_default(#[case] path: &str) {
    let response = get(&gateway("", None), path).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}

#[rstest]
#[case::index(INDEX)]
#[case::legacy(LEGACY)]
#[tokio::test]
async fn public_index_needs_a_database(#[case] path: &str) {
    let response = get(&gateway(ENABLED, None), path).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

#[tokio::test]
async fn archive_without_a_database() {
    let response = get(&gateway(ENABLED, None), ARCHIVE).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"detail":"No installable skill archive for: demo"}"#
    );
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Deserialize)]
struct Index {
    skills: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    url: String,
    digest: String,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["agent-skills"])
        .url
        .map(SecretString::from);
    let schema = from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![schema])
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    (fixture, pool)
}

fn upload() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    writer.start_file("demo/SKILL.md", options).unwrap();
    writer.write_all(b"# Demo").unwrap();
    writer.finish().unwrap().into_inner()
}

async fn assert_listing(application: &Router, digest: &str) {
    let listing = get(application, INDEX).await;
    assert_eq!(listing.status(), StatusCode::OK);
    let body = to_bytes(listing.into_body(), 4096).await.unwrap();
    let index: Index = serde_json::from_slice(&body).unwrap();
    assert_eq!(index.skills.len(), 1);
    let entry = index.skills.first().unwrap();
    assert_eq!(entry.url, format!("https://skills.example{ARCHIVE}"));
    assert_eq!(entry.digest, digest);
}

#[tokio::test]
async fn publishes_the_shared_upload() {
    let (fixture, pool) = database().await;
    let data = upload();
    let archive = build_skill_archive(&data).unwrap();
    let client = pool.get().await.unwrap();
    client.execute(
        r#"INSERT INTO "LiteLLM_SkillsTable" (skill_id, created_by, file_content) VALUES ('demo', 'owner', $1)"#,
        &[&data],
    ).await.unwrap();
    drop(client);
    let application = gateway(ENABLED, Some(pool.clone()));
    assert_listing(&application, &archive.digest).await;
    let missing = get(&application, "/v1/skills/unknown/archive").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(missing.into_body(), 1024).await.unwrap();
    assert_eq!(
        &*body,
        br#"{"detail":"No installable skill archive for: unknown"}"#
    );
    let download = get(&application, ARCHIVE).await;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let bytes = to_bytes(download.into_body(), 4096).await.unwrap();
    assert_eq!(&*bytes, archive.content.as_slice());
    pool.close();
    // A second request can only use the row cache if the reader lives across requests.
    let cached = get(&application, ARCHIVE).await;
    assert_eq!(cached.status(), StatusCode::OK);
    drop(application);
    fixture.close_async().await.unwrap();
}
