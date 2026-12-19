#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::dashboard_assets::Settings;
use betterlite_config::sections::request_root_paths::Settings as Roots;
use betterlite_server_base::middleware::request_root_paths::RootPaths;
use rstest::rstest;
use tempfile::{NamedTempFile, TempDir};
use tower::ServiceExt as _;
use tracing::subscriber::with_default;

use super::assets::{Paths, UiAssetError, decode_ui_asset_path};
use super::files::validators;
use super::mount_at;
use super::ranges::normalize;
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

#[rstest]
#[case::packaged(false, "/bin/ui", "/bin")]
#[case::non_root(true, "/var/lib/litellm/ui", "/var/lib/litellm/assets")]
fn dashboard_static_defaults(#[case] non_root: bool, #[case] ui: &str, #[case] logos: &str) {
    let settings = Settings {
        non_root,
        ui_path: None,
        assets_path: None,
    };
    let paths = Paths::resolve(&settings, Path::new("/bin/betterlite"));
    assert_eq!(paths.packaged_ui, Path::new("/bin/ui"));
    assert_eq!(paths.packaged_assets, Path::new("/bin"));
    assert_eq!(paths.runtime_ui, Path::new(ui));
    assert_eq!(paths.runtime_assets, Path::new(logos));
}

#[test]
fn dashboard_static_override() {
    let settings = Settings {
        non_root: true,
        ui_path: Some(String::new()),
        assets_path: Some("logos".to_owned()),
    };
    let paths = Paths::resolve(&settings, Path::new("/bin/betterlite"));
    assert_eq!(paths.runtime_ui, Path::new(""));
    assert_eq!(paths.runtime_assets, Path::new("logos"));
}

fn dashboard(directory: &TempDir, root: &str) -> Router {
    let settings = Settings {
        non_root: true,
        ui_path: Some(directory.path().to_str().unwrap().to_owned()),
        assets_path: None,
    };
    mount_at(
        Router::new(),
        &settings,
        root,
        &directory.path().join("proxy"),
    )
}

fn ready() -> TempDir {
    let directory = assets();
    let folder = directory.path();
    fs::write(folder.join("index.html"), "home").unwrap();
    fs::write(folder.join(".litellm_ui_ready"), "").unwrap();
    fs::write(folder.join("404.html"), "missing").unwrap();
    fs::write(folder.join("style.css"), "style").unwrap();
    fs::write(folder.join("module.mjs"), "code").unwrap();
    fs::write(folder.join("favicon.ico"), "icon").unwrap();
    fs::write(folder.join("logo.png"), "image").unwrap();
    fs::write(folder.join("flight.txt"), "flight").unwrap();
    fs::write(folder.join("_next/index.html"), "next").unwrap();
    directory
}

#[rstest]
#[case::page("/ui/", 200, "text/html; charset=utf-8", "home")]
#[case::ready("/ui/login.html", 200, "text/html; charset=utf-8", "login")]
#[case::style("/ui/style.css", 200, "text/css; charset=utf-8", "style")]
#[case::module("/ui/module.mjs", 200, "text/javascript; charset=utf-8", "code")]
#[case::favicon("/ui/favicon.ico", 200, "image/vnd.microsoft.icon", "icon")]
#[case::image("/ui/logo.png", 200, "image/png", "image")]
#[case::flight(
    "/ui/flight.txt?route=/other",
    200,
    "text/plain; charset=utf-8",
    "flight"
)]
#[case::encoded(
    "/ui/_next%2Fscript.js",
    200,
    "text/javascript; charset=utf-8",
    "bundle"
)]
#[case::script("/_next/script.js", 200, "text/javascript; charset=utf-8", "bundle")]
#[case::alias(
    "/litellm-asset-prefix/_next/script.js",
    200,
    "text/javascript; charset=utf-8",
    "bundle"
)]
#[case::next_index("/ui/_next/", 200, "text/html; charset=utf-8", "next")]
#[case::missing("/ui/x.txt", 404, "text/html; charset=utf-8", "missing")]
#[case::alias_index("/_next/", 404, "application/json", r#"{"detail":"Not Found"}"#)]
#[case::alias_missing(
    "/litellm-asset-prefix/_next/x.js",
    404,
    "application/json",
    r#"{"detail":"Not Found"}"#
)]
#[tokio::test]
async fn dashboard_static_files(
    #[case] path: &str,
    #[case] status: u16,
    #[case] mime: &str,
    #[case] body: &str,
) {
    let directory = ready();
    let response = fetch(dashboard(&directory, ""), path).await;
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), body);
}

#[rstest]
#[case::mount("/tenant/ui?x=1", "/tenant/ui/?x=1")]
#[case::alias("/tenant/_next", "/tenant/_next/")]
#[case::prefix("/litellm-asset-prefix/_next", "/litellm-asset-prefix/_next/")]
#[case::route("/tenant/ui/login?from=%2F", "/tenant/ui/login/?from=%2F")]
#[tokio::test]
async fn dashboard_static_redirect(#[case] path: &str, #[case] expected: &str) {
    let directory = assets();
    fs::write(directory.path().join("index.html"), "home").unwrap();
    let roots = RootPaths::from_settings(&Roots {
        server_root_path: String::new(),
        server_root_paths: vec!["/tenant".to_owned()],
    })
    .unwrap();
    let router = roots.wrap(dashboard(&directory, ""));
    let request = Request::get(path)
        .header(header::HOST, "dashboard.test")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("http://dashboard.test{expected}")
    );
}

#[tokio::test]
async fn dashboard_static_methods() {
    let directory = ready();
    let router = dashboard(&directory, "");
    let post = Request::post("/ui/").body(Body::empty()).unwrap();
    let denied = router.clone().oneshot(post).await.unwrap();
    assert_eq!(denied.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(denied.headers()[header::ALLOW], "GET, HEAD");
    assert_eq!(denied.headers()[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        to_bytes(denied.into_body(), 100).await.unwrap(),
        r#"{"detail":"Method Not Allowed"}"#
    );
    let head = Request::builder()
        .method(Method::HEAD)
        .uri("/ui/")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(head).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "4");
    assert!(response.headers().contains_key(header::ETAG));
    assert!(
        to_bytes(response.into_body(), 100)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn dashboard_static_validators() {
    let directory = ready();
    let router = dashboard(&directory, "");
    let first = fetch(router.clone(), "/ui/").await;
    let tag = first.headers()[header::ETAG].to_str().unwrap();
    let modified = &first.headers()[header::LAST_MODIFIED];
    let request = Request::get("/ui/")
        .header(header::IF_NONE_MATCH, format!("other, W/{tag}"))
        .body(Body::empty())
        .unwrap();
    let cached = router.clone().oneshot(request).await.unwrap();
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(cached.headers()[header::ETAG], tag);
    assert!(!cached.headers().contains_key(header::CONTENT_TYPE));
    let dated = Request::get("/ui/")
        .header(header::IF_MODIFIED_SINCE, modified)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(dated).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    let changed = Request::get("/ui/")
        .header(header::IF_NONE_MATCH, "other")
        .header(header::IF_MODIFIED_SINCE, modified)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(changed).await.unwrap().status(),
        StatusCode::OK
    );
}

#[rstest]
#[case::partial("/ui/", "bytes=1-2", 206, "om")]
#[case::outside("/ui/", "bytes=10-11", 416, "")]
#[case::missing("/ui/no", "bytes=1-2", 404, "missing")]
#[tokio::test]
async fn dashboard_static_ranges(
    #[case] path: &str,
    #[case] range: &str,
    #[case] status: u16,
    #[case] body: &str,
) {
    let directory = ready();
    let request = Request::get(path)
        .header(header::RANGE, range)
        .body(Body::empty())
        .unwrap();
    let response = dashboard(&directory, "").oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), body);
}

#[rstest]
#[case::dot(b"/%2e%2e/password")]
#[case::slash(b"/%2Fetc")]
#[case::windows(b"/dir%5Cfile")]
#[case::encoded(b"/dir%2f..%2fother")]
#[case::nul(b"/a%00")]
#[case::raw(b"/\xff")]
#[case::non_utf8(b"/%ff")]
fn dashboard_static_invalid(#[case] input: &[u8]) {
    assert!(decode_ui_asset_path(input).is_err());
}

#[test]
fn dashboard_static_decoder() {
    assert_eq!(decode_ui_asset_path(b"/a%2fb?x=..").unwrap(), "a/b");
    assert_eq!(decode_ui_asset_path(b"/a%252fb").unwrap(), "a%2fb");
    assert_eq!(decode_ui_asset_path(&vec![b'a'; 8192]).unwrap().len(), 8192);
    assert!(decode_ui_asset_path(&vec![b'a'; 8193]).is_err());
}

#[rstest]
fn replays_the_ui_asset_path_corpus(#[files("fuzz/corpus/ui_asset_path/*")] seed: PathBuf) {
    let input = fs::read(&seed).unwrap();
    let result = decode_ui_asset_path(&input);
    if seed
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("valid-")
    {
        assert_eq!(result.unwrap(), "dir/file.js");
    } else {
        assert!(result.is_err());
    }
}

#[cfg(unix)]
#[rstest]
#[case::file("escape", "/ui/escape")]
#[case::alias("_next/escape", "/_next/escape")]
#[case::nested("login/index.html", "/ui/login/")]
#[case::fallback("404.html", "/ui/missing")]
#[tokio::test]
async fn dashboard_static_symlinks(#[case] link: &str, #[case] path: &str) {
    use std::os::unix::fs::symlink;
    let directory = ready();
    let outside = NamedTempFile::new().unwrap();
    fs::write(outside.path(), "outside").unwrap();
    fs::create_dir(directory.path().join("login")).unwrap();
    fs::remove_file(directory.path().join("404.html")).unwrap();
    symlink(outside.path(), directory.path().join(link)).unwrap();
    let response = fetch(dashboard(&directory, ""), path).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        r#"{"detail":"Not Found"}"#
    );
}

#[tokio::test]
async fn dashboard_static_absent_bundle() {
    let directory = TempDir::new().unwrap();
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let router = with_default(subscriber, || dashboard(&directory, ""));
    assert!(fs::read_to_string(log.path()).unwrap().contains("WARN"));
    let response = fetch(router, "/ui/").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!response.headers().contains_key(header::CONTENT_TYPE));
}

#[rstest]
#[case::copy(false)]
#[case::fallback(true)]
#[tokio::test]
async fn dashboard_static_selection(#[case] conflict: bool) {
    let directory = TempDir::new().unwrap();
    let package = directory.path().join("ui");
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(package.join("_next")).unwrap();
    fs::write(
        package.join("index.html"),
        "/litellm-asset-prefix /litellm/.well-known/litellm-ui-config",
    )
    .unwrap();
    if conflict {
        fs::write(&runtime, "taken").unwrap();
    } else {
        fs::create_dir(&runtime).unwrap();
    }
    let settings = Settings {
        non_root: false,
        ui_path: Some(runtime.to_str().unwrap().to_owned()),
        assets_path: None,
    };
    let router = mount_at(
        Router::new(),
        &settings,
        "/edge",
        &directory.path().join("proxy"),
    );
    let response = fetch(router, "/ui/").await;
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "/edge /edge/.well-known/litellm-ui-config"
    );
    assert_eq!(runtime.join("index.html").exists(), !conflict);
    assert_eq!(
        fs::read_to_string(package.join("index.html"))
            .unwrap()
            .starts_with("/edge"),
        conflict
    );
}

#[cfg(unix)]
#[tokio::test]
async fn dashboard_static_read_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = assets();
    let folder = directory.path();
    fs::write(folder.join("index.html"), "/litellm-asset-prefix").unwrap();
    let original = fs::metadata(folder).unwrap().permissions();
    fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let router = with_default(subscriber, || dashboard(&directory, "/edge"));
    fs::set_permissions(folder, original).unwrap();
    let response = fetch(router, "/ui/").await;
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "/litellm-asset-prefix"
    );
    assert!(folder.join("login.html").exists());
    assert!(
        fs::read_to_string(log.path())
            .unwrap()
            .contains("not writable")
    );
}

#[tokio::test]
async fn dashboard_static_mounts_once() {
    let directory = assets();
    let folder = directory.path();
    fs::create_dir(folder.join("connect")).unwrap();
    fs::write(folder.join("connect/index.html"), "connect").unwrap();
    fs::write(folder.join("index.html"), "home").unwrap();
    let roots = RootPaths::from_settings(&Roots {
        server_root_path: "/gateway".to_owned(),
        server_root_paths: Vec::new(),
    })
    .unwrap();
    let router = roots.wrap(mounted(&directory));
    let response = fetch(router.clone(), "/gateway/ui/connect/").await;
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "connect"
    );
    assert!(folder.join("login.html").exists());
    let duplicate = fetch(router, "/gateway/gateway/ui/").await;
    assert_eq!(duplicate.status(), StatusCode::NOT_FOUND);
}

#[test]
fn dashboard_static_io_errors() {
    let denied = UiAssetError::Read {
        path: PathBuf::from("index.html"),
        source: io::Error::from(io::ErrorKind::PermissionDenied),
    };
    assert_eq!(denied.into_response().status(), StatusCode::UNAUTHORIZED);
    let absent = UiAssetError::Read {
        path: PathBuf::from("gone"),
        source: io::Error::from(io::ErrorKind::NotFound),
    };
    assert_eq!(absent.into_response().status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dashboard_static_long_name() {
    let directory = ready();
    let path = format!("/ui/{}", "a".repeat(300));
    let response = fetch(dashboard(&directory, ""), &path).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
}

#[tokio::test]
async fn dashboard_static_if_range() {
    let directory = ready();
    let router = dashboard(&directory, "");
    let first = fetch(router.clone(), "/ui/").await;
    let partial = Request::get("/ui/")
        .header(header::RANGE, "bytes=0-1")
        .header(header::IF_RANGE, &first.headers()[header::ETAG])
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(partial).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-1/4");
    let dated = Request::get("/ui/")
        .header(header::RANGE, "bytes=1-2")
        .header(header::IF_RANGE, &first.headers()[header::LAST_MODIFIED])
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(dated).await.unwrap().status(),
        StatusCode::PARTIAL_CONTENT
    );
    let changed = Request::get("/ui/")
        .header(header::RANGE, "bytes=0-1")
        .header(header::IF_RANGE, "other")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(changed).await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn dashboard_static_wildcard() {
    let directory = ready();
    let request = Request::get("/ui/")
        .header(header::IF_NONE_MATCH, "*")
        .body(Body::empty())
        .unwrap();
    let response = dashboard(&directory, "").oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
}

#[rstest]
#[case::root("/")]
#[case::login("/login")]
#[case::versioned("/v2/login")]
#[case::other("/litellm-asset-prefix/index.html")]
#[case::sibling("/ui-extra/")]
#[tokio::test]
async fn dashboard_static_unmounted(#[case] path: &str) {
    let directory = ready();
    let response = fetch(dashboard(&directory, ""), path).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!response.headers().contains_key(header::CONTENT_TYPE));
}

#[tokio::test]
async fn dashboard_static_empty_override() {
    let directory = TempDir::new().unwrap();
    let package = directory.path().join("ui");
    fs::create_dir_all(package.join("_next")).unwrap();
    fs::write(package.join("index.html"), "packaged").unwrap();
    let settings = Settings {
        non_root: true,
        ui_path: Some(String::new()),
        assets_path: None,
    };
    let router = mount_at(
        Router::new(),
        &settings,
        "/",
        &directory.path().join("proxy"),
    );
    let response = fetch(router, "/ui/").await;
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "packaged"
    );
}

#[tokio::test]
async fn dashboard_static_flat_export() {
    let directory = assets();
    let folder = directory.path();
    fs::write(folder.join("index.html"), "home").unwrap();
    fs::write(folder.join("404.html"), "missing").unwrap();
    fs::write(folder.join("_next/index.html"), "ignored").unwrap();
    fs::write(folder.join("_next/flat.html"), "flat").unwrap();
    fs::create_dir(folder.join("litellm-asset-prefix")).unwrap();
    fs::write(folder.join("litellm-asset-prefix/other.html"), "other").unwrap();
    let router = dashboard(&directory, "");
    assert!(folder.join("_next/flat.html").exists());
    assert!(folder.join("litellm-asset-prefix/other.html").exists());
    assert!(folder.join("404/index.html").exists());
    let response = fetch(router, "/ui/login/missing.txt").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        r#"{"detail":"Not Found"}"#
    );
}

#[cfg(unix)]
#[tokio::test]
async fn dashboard_static_alias_boundary() {
    use std::os::unix::fs::symlink;
    let directory = ready();
    symlink("../index.html", directory.path().join("_next/link")).unwrap();
    let router = dashboard(&directory, "");
    let blocked = fetch(router.clone(), "/_next/link").await;
    assert_eq!(blocked.status(), StatusCode::NOT_FOUND);
    let response = fetch(router, "/ui/_next/link").await;
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), "home");
}

#[tokio::test]
async fn dashboard_static_rewrite_once() {
    let directory = ready();
    let index = directory.path().join("index.html");
    fs::write(&index, "/litellm-asset-prefix/app").unwrap();
    let original = fetch(dashboard(&directory, "/first"), "/ui/").await;
    assert_eq!(
        to_bytes(original.into_body(), 1024).await.unwrap(),
        "/first/app"
    );
    let later = fetch(dashboard(&directory, "/second"), "/ui/").await;
    assert_eq!(
        to_bytes(later.into_body(), 1024).await.unwrap(),
        "/first/app"
    );
}

#[tokio::test]
async fn dashboard_static_encoded_slash() {
    let directory = ready();
    let route = directory.path().join("connect");
    fs::create_dir(&route).unwrap();
    fs::write(route.join("index.html"), "connect").unwrap();
    let response = fetch(dashboard(&directory, ""), "/ui/connect%2F").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap(),
        "connect"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn dashboard_static_symlink_loop() {
    use std::os::unix::fs::symlink;
    let directory = ready();
    symlink("cycle", directory.path().join("_next/cycle")).unwrap();
    let response = fetch(dashboard(&directory, ""), "/_next/cycle").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap(),
        r#"{"detail":"Not Found"}"#
    );
}

#[test]
fn dashboard_static_mtime_bounds() {
    let last = UNIX_EPOCH
        .checked_add(Duration::from_secs(253_402_300_799))
        .unwrap();
    let future = last.checked_add(Duration::from_secs(1)).unwrap();
    let past = UNIX_EPOCH.checked_sub(Duration::from_secs(1)).unwrap();
    assert!(validators(past, 4).is_none());
    assert_eq!(
        validators(UNIX_EPOCH, 4).unwrap().1,
        "Thu, 01 Jan 1970 00:00:00 GMT"
    );
    assert_eq!(
        validators(last, 4).unwrap().1,
        "Fri, 31 Dec 9999 23:59:59 GMT"
    );
    assert!(validators(future, 4).is_none());
}

#[rstest]
#[case::missing_equals("bytes", "Malformed range header.")]
#[case::units("items=0-1", "Only support bytes range")]
#[case::no_numbers("bytes=abc", "Range header: range must be requested")]
#[case::invalid_end("bytes=2-abc", "Range header: range must be requested")]
#[case::dash("bytes=-", "Range header: range must be requested")]
#[case::reversed("bytes=2-1", "Range header: start must be less than end")]
#[tokio::test]
async fn dashboard_static_bad_range(#[case] range: &str, #[case] message: &str) {
    let directory = ready();
    let request = Request::get("/ui/")
        .header(header::RANGE, range)
        .body(Body::empty())
        .unwrap();
    let response = dashboard(&directory, "").oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert!(!response.headers().contains_key(header::CONTENT_RANGE));
    assert!(!response.headers().contains_key(header::ETAG));
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), message);
}

#[rstest]
#[case::oversized("bytes=-10", "bytes 0-3/4", "0123")]
#[case::suffix("bytes=-2", "bytes 2-3/4", "23")]
#[case::last("bytes=3-3", "bytes 3-3/4", "3")]
#[case::open("bytes=1-", "bytes 1-3/4", "123")]
#[case::clamped("bytes=2-90", "bytes 2-3/4", "23")]
#[case::tolerant("Bytes = 01 - 2", "bytes 1-2/4", "12")]
#[case::adjacent("bytes=2-3,0-1", "bytes 0-3/4", "0123")]
#[case::overlap("bytes=0-1,1-2", "bytes 0-2/4", "012")]
#[case::mixed("bytes=bad,0-0,-", "bytes 0-0/4", "0")]
#[tokio::test]
async fn dashboard_static_range_bounds(
    #[case] range: &str,
    #[case] expected: &str,
    #[case] body: &str,
) {
    let directory = ready();
    fs::write(directory.path().join("index.html"), "0123").unwrap();
    let request = Request::get("/ui/")
        .header(header::RANGE, range)
        .body(Body::empty())
        .unwrap();
    let response = dashboard(&directory, "").oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], expected);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert!(response.headers().contains_key(header::ETAG));
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), body);
}

#[rstest]
#[case::at_end("bytes=4-")]
#[case::past_end("bytes=6-5")]
#[case::zero_suffix("bytes=-0")]
#[case::disjoint("bytes=0-0,2-3")]
#[case::priority("bytes=2-1,5-")]
#[tokio::test]
async fn dashboard_static_unsatisfied(#[case] range: &str) {
    let directory = ready();
    let request = Request::get("/ui/")
        .header(header::RANGE, range)
        .body(Body::empty())
        .unwrap();
    let response = dashboard(&directory, "").oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */4");
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert!(!response.headers().contains_key(header::ETAG));
    assert!(
        to_bytes(response.into_body(), 100)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn dashboard_static_range_order() {
    let directory = ready();
    let router = dashboard(&directory, "");
    let first = fetch(router.clone(), "/ui/").await;
    let dated = Request::get("/ui/")
        .header(
            header::IF_MODIFIED_SINCE,
            &first.headers()[header::LAST_MODIFIED],
        )
        .header(header::RANGE, "bytes=abc")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.clone().oneshot(dated).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );
    let stale = Request::get("/ui/")
        .header(header::IF_RANGE, "stale")
        .header(header::RANGE, "items=0-2")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        router.oneshot(stale).await.unwrap().status(),
        StatusCode::OK
    );
}

#[test]
fn dashboard_static_range_limit() {
    let limit = ["0-0"; 100].join(",");
    let accepted = format!("bytes={limit}");
    let ignored = format!("{accepted},1-2");
    assert_eq!(
        normalize(accepted.as_bytes(), 4).unwrap().unwrap(),
        "bytes=0-0"
    );
    assert!(normalize(ignored.as_bytes(), 4).unwrap().is_none());
    assert!(normalize(b"bytes=0-", 0).is_err());
    assert!(normalize(b"\xff", 4).is_err());
}

#[rstest]
fn replays_the_ui_asset_range_corpus(#[files("fuzz/corpus/ui_asset_range/*")] seed: PathBuf) {
    let input = fs::read(&seed).unwrap();
    let result = normalize(&input, 4);
    if seed
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("valid-")
    {
        assert_eq!(result.unwrap().unwrap(), "bytes=0-3");
    } else {
        assert!(result.is_err());
    }
}

#[test]
fn dashboard_static_range_numbers() {
    let overflow = b"bytes=-18446744073709551616";
    assert_eq!(normalize(overflow, 4).unwrap().unwrap(), "bytes=0-3");
    assert_eq!(
        normalize(b"bytes=1-18446744073709551616", 4)
            .unwrap()
            .unwrap(),
        "bytes=1-3"
    );
    assert_eq!(
        normalize(b"bytes=0-3,1-2", 4).unwrap().unwrap(),
        "bytes=0-3"
    );
    assert_eq!(
        normalize(b"bytes=2-abc", 4).unwrap_err().to_string(),
        "Range header: range must be requested"
    );
}
