#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use serde_json::value::RawValue;
use tower::ServiceExt as _;

use crate::routes::router;
use crate::routes::tests::state_for;

// every docs setting starts unset so the host running the tests cannot move the route
const FIXED_ENVIRONMENT: [(&str, Option<&str>); 7] = [
    ("DOCS_URL", None),
    ("REDOC_URL", None),
    ("OPENAPI_URL", None),
    ("NO_DOCS", None),
    ("NO_REDOC", None),
    ("NO_OPENAPI", None),
    ("ROOT_REDIRECT_URL", None),
];

#[derive(serde::Deserialize)]
struct ServedDocument {
    paths: BTreeMap<String, BTreeMap<String, Box<RawValue>>>,
}

#[must_use]
fn master_key_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap()
}

#[must_use]
fn document_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target/terraform-openapi/openapi.json")
}

#[tokio::test]
async fn writes_gateway_document() {
    let config = master_key_config();
    let application = temp_env::with_vars(FIXED_ENVIRONMENT, || {
        router(
            state_for(&config),
            Arc::new(AtomicBool::new(false)),
            Router::new(),
            Router::new(),
        )
    });
    let request = Request::get("/openapi.json")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = application.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let document: ServedDocument = serde_json::from_slice(body.as_ref()).unwrap();
    assert!(
        !document.paths.is_empty(),
        "the gateway's document lists no paths"
    );
    let path = document_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body.as_ref()).unwrap();
}
