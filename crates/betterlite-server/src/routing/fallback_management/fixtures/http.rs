#![cfg(test)]
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, sync::Arc, sync::atomic::AtomicBool};
use tower::ServiceExt as _;
const CONFIG: &str = include_str!("gateway.yaml");
#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn state(extra: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::<String, String>::new();
    let yaml = format!("{CONFIG}{extra}");
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    state_for(&config)
}

pub(crate) async fn post(body: &'static str) -> (u16, String) {
    let shutdown = Arc::new(AtomicBool::new(false));
    let gateway = router(state(""), shutdown, Router::new(), Router::new());
    send(&gateway, "POST", "/fallback", body).await
}

pub(crate) async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: &'static str,
) -> (u16, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

pub(crate) async fn provision() -> (PostgresFixture, Arc<ServerState>) {
    let environment = Environment::parse_from(["test"]);
    let url = environment.url.map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), schema);
    let fixture = task.resolve().await.unwrap();
    let database = fixture.options.url.expose_secret();
    let yaml = format!("  store_model_in_db: true\n  database_url: '{database}'\n");
    (fixture, state(&yaml))
}
