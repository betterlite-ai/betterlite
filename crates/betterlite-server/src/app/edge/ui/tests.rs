#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use tempfile::TempDir;
use tower::ServiceExt as _;

use crate::app::edge::mount_public;
use crate::routes::tests::state_for;

fn assets() -> TempDir {
    let directory = TempDir::new().unwrap();
    let folder = directory.path();
    fs::create_dir_all(folder.join("_next")).unwrap();
    fs::write(folder.join("_next/script.js"), "bundle").unwrap();
    fs::write(folder.join("login.html"), "login").unwrap();
    directory
}

fn mounted(directory: &TempDir) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("SERVER_ROOT_PATH".to_owned(), "/gateway".to_owned())]),
    }
    .load("general_settings: {master_key: sk-master}")
    .unwrap();
    let state = state_for(&config);
    temp_env::with_var("LITELLM_UI_PATH", Some(directory.path()), || {
        mount_public(Router::new(), &state)
    })
}

async fn fetch(router: Router, path: &str) -> Response {
    let request = Request::get(path).body(Body::empty()).unwrap();
    router.oneshot(request).await.unwrap()
}

#[rstest]
#[case::index("/ui/", "/gateway/_next/script.js")]
#[case::asset("/_next/script.js", "bundle")]
#[case::prefixed("/litellm-asset-prefix/_next/script.js", "bundle")]
#[case::restructured("/ui/login/", "login")]
#[tokio::test]
async fn ui_serves_public_files(#[case] path: &str, #[case] expected: &str) {
    let directory = assets();
    fs::write(
        directory.path().join("index.html"),
        "/litellm-asset-prefix/_next/script.js",
    )
    .unwrap();
    let response = fetch(mounted(&directory), path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(bytes, expected);
}

#[tokio::test]
async fn ui_directory_redirect_keeps_the_public_mount() {
    let directory = assets();
    fs::write(directory.path().join("index.html"), "home").unwrap();
    let response = fetch(mounted(&directory), "/ui/login?next=home").await;
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/gateway/ui/login/?next=home"
    );
}

#[rstest]
#[case::missing_index("/_next/script.js")]
#[case::prefixed_asset("/litellm-asset-prefix/_next/script.js")]
#[case::html("/ui/login.html")]
#[tokio::test]
async fn ui_missing_index_mounts_nothing(#[case] path: &str) {
    let directory = assets();
    let response = fetch(mounted(&directory), path).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(directory.path().join("login.html").exists());
}

#[tokio::test]
async fn ui_restructure_failure_mounts_nothing() {
    let directory = assets();
    fs::write(directory.path().join("index.html"), "home").unwrap();
    fs::write(directory.path().join("login"), "conflict").unwrap();
    let response = fetch(mounted(&directory), "/ui/").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
