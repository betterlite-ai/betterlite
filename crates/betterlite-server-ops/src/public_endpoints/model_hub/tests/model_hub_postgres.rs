use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_db::health_check_rows::{HealthCheckIdSource, HealthCheckRows, NewHealthCheck};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::schema_daily_usage::ADD_HEALTH_CHECK_TABLE;
use betterlite_db::schema_policy_resources::HEALTH_CHECK_LATEST_PER_MODEL;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_server_management::management_envelopes::ListResponse;
use betterlite_server_ops::public_endpoints::model_hub::health::DatabaseHealthSnapshots;
use betterlite_server_ops::public_endpoints::model_hub::ports::ModelGroupCatalog;
use betterlite_server_ops::public_endpoints::model_hub::{
    ModelHubState, legacy_model_hub_routes, v1_model_hub_routes,
};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::{Config, NoTls};
use tower::ServiceExt as _;

use super::support::{Groups, InstalledRouter, catalog, group, names};

const SCHEMA: &str = "model_hub_tests";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn configured_url() -> Option<SecretString> {
    Environment::parse_from(["model-hub-tests"])
        .url
        .map(SecretString::from)
}

fn pool(url: &SecretString) -> Pool {
    let mut config: Config = url
        .expose_secret()
        .parse()
        .expect("the database url parses");
    config.options(format!("-csearch_path={SCHEMA}"));
    let manager = Manager::new(config, NoTls);
    Pool::builder(manager)
        .max_size(4)
        .build()
        .expect("the pool builds")
}

struct Database {
    fixture: PostgresFixture,
    store: PostgresStore,
}

async fn start() -> Database {
    let statements = vec![
        format!("CREATE SCHEMA IF NOT EXISTS \"{SCHEMA}\""),
        format!("SET search_path TO \"{SCHEMA}\""),
        str::from_utf8(ADD_HEALTH_CHECK_TABLE.bytes)
            .expect("the table migration is UTF-8")
            .to_owned(),
        str::from_utf8(HEALTH_CHECK_LATEST_PER_MODEL.bytes)
            .expect("the index migration is UTF-8")
            .to_owned(),
    ];
    let fixture = PostgresFixture::provision_with_statements(configured_url().as_ref(), statements)
        .resolve()
        .await
        .expect("the fixture starts");
    let store = PostgresStore {
        pool: Some(pool(&fixture.options.url)),
    };
    Database { fixture, store }
}

impl Database {
    fn rows(&self) -> HealthCheckRows {
        HealthCheckRows {
            store: self.store.clone(),
            new_id: Arc::new(|| uuid::Uuid::new_v4().to_string()),
        }
    }

    async fn finish(self) {
        if let Some(pool) = self.store.pool {
            pool.close();
        }
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

// a store with no pool: every call reaches the driver's "No DB Connected" error without a database
fn unconnected() -> HealthCheckRows {
    let new_id: HealthCheckIdSource = Arc::new(|| String::from("unused-id"));
    HealthCheckRows {
        store: PostgresStore { pool: None },
        new_id,
    }
}

fn hub_state(rows: HealthCheckRows, groups: &[&str]) -> ModelHubState {
    let entries: Vec<(&str, Option<ModelGroupInfo>)> = groups
        .iter()
        .copied()
        .map(|name| (name, Some(group(name))))
        .collect();
    let catalog_port: Option<Arc<dyn ModelGroupCatalog>> = Some(Arc::new(catalog(&entries)));
    ModelHubState {
        catalog: Arc::new(InstalledRouter(catalog_port)),
        public_model_groups: Arc::new(Groups {
            groups: Some(names(groups)),
        }),
        health: Some(Arc::new(DatabaseHealthSnapshots { rows })),
    }
}

fn new_check(name: &str, status: &str, response_time_ms: Option<f64>) -> NewHealthCheck {
    NewHealthCheck {
        model_name: name.to_owned(),
        model_id: None,
        status: status.to_owned(),
        healthy_count: 1,
        unhealthy_count: 0,
        error_message: None,
        response_time_ms,
        checked_by: None,
    }
}

fn get(path: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .header("host", "testserver")
        .body(Body::empty())
        .expect("the request builds")
}

async fn body_text(application: Router, path: &str) -> (StatusCode, String) {
    let response = application
        .oneshot(get(path))
        .await
        .expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("the body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
    (status, text)
}

#[derive(Deserialize)]
struct Row {
    model_group: String,
    health_status: Option<String>,
    health_response_time: Option<f64>,
    health_checked_at: Option<String>,
}

#[tokio::test]
async fn model_hub_postgres_enriches_the_page_from_the_health_table() {
    let database = start().await;
    database
        .rows()
        .save_result(&new_check("model-a", "healthy", Some(12.5_f64)))
        .await
        .expect("the healthy row saves");
    database
        .rows()
        .save_result(&new_check("model-b", "unhealthy", None))
        .await
        .expect("the unhealthy row saves");
    let legacy = legacy_model_hub_routes(hub_state(database.rows(), &["model-a", "model-b"]));
    let (status, text) = body_text(legacy, "/public/model_hub").await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<Row> = serde_json::from_str(&text).expect("the rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].model_group, "model-a");
    assert_eq!(rows[0].health_status.as_deref(), Some("healthy"));
    assert_eq!(rows[0].health_response_time, Some(12.5_f64));
    assert!(
        rows[0]
            .health_checked_at
            .as_deref()
            .is_some_and(|value| value.ends_with("+00:00")),
        "{:?}",
        rows[0].health_checked_at
    );
    assert_eq!(rows[1].health_status.as_deref(), Some("unhealthy"));
    let v1 = v1_model_hub_routes(hub_state(database.rows(), &["model-a", "model-b"]));
    let (v1_status, v1_text) = body_text(v1, "/public/v1/model_hub").await;
    assert_eq!(v1_status, StatusCode::OK);
    let listed: ListResponse<Row> = serde_json::from_str(&v1_text).expect("the page");
    assert_eq!(listed.data.len(), 2);
    assert_eq!(listed.data[0].model_group, "model-a");
    assert_eq!(listed.data[0].health_status.as_deref(), Some("healthy"));
    database.finish().await;
}

#[tokio::test]
async fn model_hub_postgres_lists_without_health_when_the_store_read_fails() {
    let legacy = legacy_model_hub_routes(hub_state(unconnected(), &["model-a"]));
    let (status, text) = body_text(legacy, "/public/model_hub").await;
    assert_eq!(status, StatusCode::OK);
    let rows: Vec<Row> = serde_json::from_str(&text).expect("the rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].health_status, None);
    let v1 = v1_model_hub_routes(hub_state(unconnected(), &["model-a"]));
    let (v1_status, v1_text) = body_text(v1, "/public/v1/model_hub").await;
    assert_eq!(v1_status, StatusCode::OK);
    let listed: ListResponse<Row> = serde_json::from_str(&v1_text).expect("the page");
    assert_eq!(listed.data.len(), 1);
    assert_eq!(listed.data[0].health_status, None);
}
