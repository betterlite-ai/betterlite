#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::routing::get;
use rstest::rstest;
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::AppSetupError;
use super::cors::{CorsConfig, cors_config, cors_layer};
use super::ui_content::{
    FolderAccess, folder_access, restructure_file, restructure_ui_folder,
    restructure_ui_folder_with, restructure_ui_html, rewrite_root_path, rewrite_root_path_with,
};
use super::ui_folder::{
    NON_ROOT_ENV, UI_PATH_ENV, UiFolderRole, invalid_ui_message, is_ui_restructured,
    runtime_ui_path, select_ui_folder, try_populate_ui_folder, validate_ui_folder,
};

const EXPOSED_HEADERS: &str = "x-litellm-semantic-filter,x-litellm-semantic-filter-tools,x-litellm-adaptive-router-model,x-litellm-applied-guardrails,x-litellm-guardrail-scan-id,x-litellm-guardrail-scan-metadata,x-litellm-cache-key";
const ALLOWED_METHODS: &str = "DELETE,GET,HEAD,OPTIONS,PATCH,POST,PUT,QUERY";
const MARKER: &str = ".litellm_ui_ready";
const ASSET_PREFIX: &str = "/litellm-asset-prefix";
const UI_CONFIG: &str = "/litellm/.well-known/litellm-ui-config";

fn temp_dir() -> TempDir {
    TempDir::new().expect("a temp directory")
}

fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn write_file(path: &Path, contents: &str) {
    fs::write(path, contents).expect("the test file");
}

fn read_file(path: &Path) -> String {
    fs::read_to_string(path).expect("the test file reads back")
}

fn make_dir(path: &Path) {
    fs::create_dir_all(path).expect("the test directory");
}

fn seed_valid_ui(root: &Path) {
    make_dir(root);
    write_file(&root.join("index.html"), "index");
    make_dir(&root.join("_next"));
}

async fn cors_headers(
    config: &CorsConfig,
    method: Method,
    origin: Option<&str>,
    extra: &[(&str, &str)],
) -> (StatusCode, HeaderMap) {
    let app = Router::new()
        .route("/", get(|| async { "ok" }))
        .layer(cors_layer(config));
    let mut builder = Request::builder().method(method).uri("/");
    if let Some(origin_value) = origin {
        builder = builder.header(header::ORIGIN, origin_value);
    }
    for (name, value) in extra {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Body::empty()).expect("the request");
    let response = app.oneshot(request).await.expect("the cors response");
    let (parts, _body) = response.into_parts();
    (parts.status, parts.headers)
}

fn header_text(headers: &HeaderMap, name: header::HeaderName) -> String {
    headers
        .get(name)
        .expect("the response header")
        .to_str()
        .expect("a text header")
        .to_owned()
}

#[test]
fn cors_unset_origins_are_a_wildcard_without_credentials() {
    let config = cors_config(None, None);

    assert_eq!(config.origins, vec!["*".to_owned()]);
    assert!(!config.allow_credentials);
}

#[rstest]
#[case::empty("")]
#[case::spaces("   ")]
#[case::tab("\t")]
fn cors_blank_origins_are_a_wildcard(#[case] raw: &str) {
    let config = cors_config(Some(raw), None);

    assert_eq!(config.origins, vec!["*".to_owned()], "origins {raw:?}");
}

#[test]
fn cors_listed_origins_are_trimmed_and_keep_credentials() {
    let config = cors_config(Some(" https://a.test , https://b.test ,, "), None);

    assert_eq!(
        config.origins,
        vec!["https://a.test".to_owned(), "https://b.test".to_owned()]
    );
    assert!(config.allow_credentials, "no wildcard means credentials on");
}

#[test]
fn cors_only_separators_give_an_empty_origin_list() {
    let config = cors_config(Some(",,"), None);

    assert!(config.origins.is_empty(), "every entry stays out");
    assert!(
        config.allow_credentials,
        "an empty list holds no wildcard, so credentials stay on"
    );
}

#[rstest]
#[case::true_word("*", "true", true)]
#[case::uppercase("*", "TRUE", true)]
#[case::padded("*", " true ", true)]
#[case::false_word("https://a.test", "false", false)]
#[case::one("https://a.test", "1", false)]
#[case::empty("https://a.test", "", false)]
#[case::spaces("https://a.test", "  ", false)]
fn cors_explicit_credentials_win_over_the_wildcard_default(
    #[case] origins: &str,
    #[case] raw: &str,
    #[case] expected: bool,
) {
    let config = cors_config(Some(origins), Some(raw));

    assert_eq!(config.allow_credentials, expected, "credentials {raw:?}");
}

#[tokio::test]
async fn cors_layer_wildcard_without_credentials_answers_a_star() {
    let config = CorsConfig {
        origins: vec!["*".to_owned()],
        allow_credentials: false,
    };

    let (status, headers) = cors_headers(&config, Method::GET, Some("https://a.test"), &[]).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "*"
    );
    assert!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none()
    );
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_EXPOSE_HEADERS),
        EXPOSED_HEADERS
    );
    assert_eq!(header_text(&headers, header::VARY), "origin");
}

#[tokio::test]
async fn cors_layer_wildcard_with_credentials_mirrors_the_origin() {
    let config = CorsConfig {
        origins: vec!["*".to_owned()],
        allow_credentials: true,
    };

    let (_, headers) = cors_headers(&config, Method::GET, Some("https://a.test"), &[]).await;

    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "https://a.test"
    );
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
        "true"
    );
}

#[tokio::test]
async fn cors_layer_without_an_origin_sends_no_allow_origin_or_credentials() {
    let config = CorsConfig {
        origins: vec!["*".to_owned()],
        allow_credentials: true,
    };

    let (_, headers) = cors_headers(&config, Method::GET, None, &[]).await;

    assert!(
        headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
        "a mirror needs an origin to echo"
    );
    assert!(
        headers
            .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .is_none()
    );
}

#[tokio::test]
async fn cors_layer_listed_origins_answer_the_allowed_origin_only() {
    let config = CorsConfig {
        origins: vec!["https://a.test".to_owned()],
        allow_credentials: true,
    };

    let (_, allowed) = cors_headers(&config, Method::GET, Some("https://a.test"), &[]).await;
    let (_, denied) = cors_headers(&config, Method::GET, Some("https://b.test"), &[]).await;

    assert_eq!(
        header_text(&allowed, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "https://a.test"
    );
    assert_eq!(
        header_text(&allowed, header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
        "true"
    );
    assert!(
        denied.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
        "an unlisted origin gets no answer"
    );
}

#[tokio::test]
async fn cors_layer_preflight_lists_methods_headers_and_max_age() {
    let config = CorsConfig {
        origins: vec!["*".to_owned()],
        allow_credentials: false,
    };
    let extra = [
        ("access-control-request-method", "POST"),
        ("access-control-request-headers", "x-one,x-two"),
    ];

    let (status, headers) =
        cors_headers(&config, Method::OPTIONS, Some("https://a.test"), &extra).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "*"
    );
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_METHODS),
        ALLOWED_METHODS
    );
    assert_eq!(
        header_text(&headers, header::ACCESS_CONTROL_ALLOW_HEADERS),
        "x-one,x-two"
    );
    assert_eq!(header_text(&headers, header::ACCESS_CONTROL_MAX_AGE), "600");
    assert!(
        headers.get(header::ACCESS_CONTROL_EXPOSE_HEADERS).is_none(),
        "a preflight response exposes nothing"
    );
}

#[test]
fn validate_ui_folder_requires_index_html_and_next_directory() {
    let temp = temp_dir();
    let root = temp.path().join("ui");

    assert!(!validate_ui_folder(&root), "a missing folder is invalid");
    make_dir(&root);
    assert!(!validate_ui_folder(&root), "an empty folder is invalid");
    write_file(&root.join("index.html"), "index");
    assert!(
        !validate_ui_folder(&root),
        "a folder without _next is invalid"
    );
    make_dir(&root.join("_next"));
    assert!(validate_ui_folder(&root), "index.html and _next suffice");
}

#[test]
fn is_ui_restructured_accepts_the_ready_marker() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join(MARKER), "");

    assert!(is_ui_restructured(&root));
}

#[test]
fn is_ui_restructured_ignores_a_missing_folder() {
    let temp = temp_dir();

    assert!(!is_ui_restructured(&temp.path().join("ui")));
}

#[test]
fn is_ui_restructured_detects_a_route_folder_with_an_index() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("login"));
    write_file(&root.join("index.html"), "index");
    write_file(&root.join("login").join("index.html"), "login");

    assert!(is_ui_restructured(&root));
}

#[test]
fn is_ui_restructured_requires_the_root_index_html() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("login"));
    write_file(&root.join("login").join("index.html"), "login");

    assert!(!is_ui_restructured(&root));
}

#[test]
fn is_ui_restructured_skips_underscore_folders() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("_next"));
    write_file(&root.join("index.html"), "index");
    write_file(&root.join("_next").join("index.html"), "chunk");

    assert!(
        !is_ui_restructured(&root),
        "_next is not a restructured route"
    );
}

#[test]
fn is_ui_restructured_ignores_plain_files() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("index.html"), "index");
    write_file(&root.join("login.html"), "login");

    assert!(!is_ui_restructured(&root));
}

#[test]
fn non_root_true_moves_the_default_runtime_folder() {
    let packaged = PathBuf::from("/srv/packaged/ui");
    let env = env_of(&[(NON_ROOT_ENV, "TRUE")]);

    assert_eq!(
        runtime_ui_path(&env, &packaged),
        PathBuf::from("/var/lib/litellm/ui")
    );
}

#[rstest]
#[case::false_word("false")]
#[case::one("1")]
#[case::empty("")]
#[case::other(" yes ")]
fn non_root_false_and_absent_keep_the_packaged_default(#[case] raw: &str) {
    let packaged = PathBuf::from("/srv/packaged/ui");
    let env = env_of(&[(NON_ROOT_ENV, raw)]);

    assert_eq!(runtime_ui_path(&env, &packaged), packaged, "value {raw:?}");
    assert_eq!(runtime_ui_path(&BTreeMap::new(), &packaged), packaged);
}

#[test]
fn ui_path_overrides_the_default_runtime_folder() {
    let packaged = PathBuf::from("/srv/packaged/ui");
    let env = env_of(&[(NON_ROOT_ENV, "true"), (UI_PATH_ENV, "/data/ui")]);

    assert_eq!(runtime_ui_path(&env, &packaged), PathBuf::from("/data/ui"));
    let empty = env_of(&[(UI_PATH_ENV, "")]);
    assert_eq!(runtime_ui_path(&empty, &packaged), PathBuf::from(""));
}

#[test]
fn select_ui_folder_keeps_the_packaged_folder_when_the_runtime_matches() {
    let temp = temp_dir();
    let packaged = temp.path().join("packaged");
    seed_valid_ui(&packaged);

    let chosen = select_ui_folder(&BTreeMap::new(), &packaged);

    assert_eq!(chosen, packaged);
}

#[test]
fn select_ui_folder_uses_a_pre_restructured_runtime_folder() {
    let temp = temp_dir();
    let packaged = temp.path().join("packaged");
    seed_valid_ui(&packaged);
    let runtime = temp.path().join("runtime");
    seed_valid_ui(&runtime);
    write_file(&runtime.join(MARKER), "");
    let env = env_of(&[(UI_PATH_ENV, runtime.to_str().expect("a utf-8 path"))]);

    let chosen = select_ui_folder(&env, &packaged);

    assert_eq!(chosen, runtime);
}

#[test]
fn select_ui_folder_uses_a_runtime_folder_that_has_content() {
    let temp = temp_dir();
    let packaged = temp.path().join("packaged");
    seed_valid_ui(&packaged);
    let runtime = temp.path().join("runtime");
    make_dir(&runtime);
    write_file(&runtime.join("stale.html"), "stale");
    let env = env_of(&[(UI_PATH_ENV, runtime.to_str().expect("a utf-8 path"))]);

    let chosen = select_ui_folder(&env, &packaged);

    assert_eq!(chosen, runtime, "content is restructured in place later");
}

#[test]
fn select_ui_folder_populates_an_empty_runtime_folder() {
    let temp = temp_dir();
    let packaged = temp.path().join("packaged");
    seed_valid_ui(&packaged);
    write_file(&packaged.join("login.html"), "login");
    let runtime = temp.path().join("runtime");
    let env = env_of(&[(UI_PATH_ENV, runtime.to_str().expect("a utf-8 path"))]);

    let chosen = select_ui_folder(&env, &packaged);

    assert_eq!(chosen, runtime);
    assert_eq!(read_file(&runtime.join("login.html")), "login");
    assert!(runtime.join("_next").is_dir(), "the copy is recursive");
}

#[test]
fn select_ui_folder_falls_back_when_the_runtime_folder_cannot_be_created() {
    let temp = temp_dir();
    let packaged = temp.path().join("packaged");
    seed_valid_ui(&packaged);
    let blocker = temp.path().join("blocker");
    write_file(&blocker, "not a directory");
    let runtime = blocker.join("ui");
    let env = env_of(&[(UI_PATH_ENV, runtime.to_str().expect("a utf-8 path"))]);

    let chosen = select_ui_folder(&env, &packaged);

    assert_eq!(chosen, packaged);
}

#[test]
fn packaged_ui_message_names_an_invalid_folder() {
    let path = PathBuf::from("/srv/ui");

    assert_eq!(
        invalid_ui_message(UiFolderRole::Packaged, &path, false).as_deref(),
        Some("Packaged UI at /srv/ui is invalid or incomplete. UI may not function correctly.")
    );
    assert!(invalid_ui_message(UiFolderRole::Packaged, &path, true).is_none());
}

#[test]
fn selected_ui_message_names_an_invalid_folder() {
    let path = PathBuf::from("/srv/ui");

    assert_eq!(
        invalid_ui_message(UiFolderRole::Selected, &path, false).as_deref(),
        Some("Selected UI path /srv/ui is invalid or incomplete. UI may not work correctly.")
    );
    assert!(invalid_ui_message(UiFolderRole::Selected, &path, true).is_none());
}

#[test]
fn try_populate_copies_the_source_into_an_empty_target() {
    let temp = temp_dir();
    let source = temp.path().join("source");
    seed_valid_ui(&source);
    write_file(&source.join("login.html"), "login");
    let target = temp.path().join("target");

    try_populate_ui_folder(&source, &target).expect("the copy");

    assert_eq!(read_file(&target.join("login.html")), "login");
    assert!(target.join("_next").is_dir());
}

#[test]
fn try_populate_refuses_a_non_empty_target() {
    let temp = temp_dir();
    let source = temp.path().join("source");
    seed_valid_ui(&source);
    let target = temp.path().join("target");
    make_dir(&target);
    write_file(&target.join("kept.html"), "kept");

    let outcome = try_populate_ui_folder(&source, &target);

    assert!(matches!(outcome, Err(AppSetupError::InvalidPopulateState)));
    assert_eq!(read_file(&target.join("kept.html")), "kept");
}

#[test]
fn folder_access_reports_a_writable_folder_and_a_missing_one() {
    let temp = temp_dir();

    assert_eq!(folder_access(temp.path()), FolderAccess::Writable);
    assert_eq!(
        folder_access(&temp.path().join("missing")),
        FolderAccess::ReadOnly
    );
}

#[test]
fn restructure_moves_page_files_into_route_folders() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("nested"));
    write_file(&root.join("login.html"), "login");
    write_file(&root.join("index.html"), "root");
    write_file(&root.join("nested").join("page.html"), "page");

    restructure_ui_html(&root).expect("the restructure");

    assert_eq!(read_file(&root.join("login").join("index.html")), "login");
    assert_eq!(read_file(&root.join("index.html")), "root");
    assert_eq!(
        read_file(&root.join("nested").join("page").join("index.html")),
        "page"
    );
    assert!(!root.join("login.html").exists());
    assert!(!root.join("nested").join("page.html").exists());
}

#[test]
fn restructure_skips_next_and_asset_prefix_folders() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("_next"));
    make_dir(&root.join("litellm-asset-prefix"));
    write_file(&root.join("_next").join("chunk.html"), "chunk");
    write_file(
        &root.join("litellm-asset-prefix").join("asset.html"),
        "asset",
    );

    restructure_ui_html(&root).expect("the restructure");

    assert!(root.join("_next").join("chunk.html").exists());
    assert!(
        root.join("litellm-asset-prefix")
            .join("asset.html")
            .exists()
    );
}

#[test]
fn restructure_keeps_non_html_and_nested_index_files() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root.join("route"));
    write_file(&root.join("notes.txt"), "notes");
    write_file(&root.join("route").join("index.html"), "route");

    restructure_ui_html(&root).expect("the restructure");

    assert!(root.join("notes.txt").exists());
    assert!(root.join("route").join("index.html").exists());
    assert!(!root.join("route").join("index").exists());
}

#[test]
fn restructure_does_not_descend_into_a_symlinked_folder() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    let shared = temp.path().join("shared");
    make_dir(&root);
    make_dir(&shared);
    write_file(&shared.join("linked.html"), "linked");
    symlink(&shared, root.join("linked")).expect("the symlink");

    restructure_ui_html(&root).expect("the restructure");

    assert!(
        shared.join("linked.html").exists(),
        "os.walk lists a symlinked folder but does not descend into it"
    );
}

#[test]
fn restructure_missing_root_is_a_no_op() {
    let temp = temp_dir();

    restructure_ui_html(&temp.path().join("missing")).expect("a missing root is fine");
}

#[test]
fn restructure_ui_html_reports_a_page_with_a_blocked_target_folder() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("blocked"), "not a directory");
    write_file(&root.join("blocked.html"), "page");

    let outcome = restructure_ui_html(&root);

    assert!(matches!(outcome, Err(AppSetupError::Io { .. })));
}

#[test]
fn restructure_ui_folder_skips_a_pre_restructured_folder() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join(MARKER), "");
    write_file(&root.join("login.html"), "login");

    restructure_ui_folder(&root).expect("the skip");

    assert!(root.join("login.html").exists());
}

#[test]
fn restructure_ui_folder_reports_a_blocked_target_folder() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("blocked"), "not a directory");
    write_file(&root.join("blocked.html"), "page");

    let outcome = restructure_ui_folder(&root);

    assert!(matches!(outcome, Err(AppSetupError::Io { .. })));
}

#[test]
fn restructure_ui_folder_with_read_only_changes_nothing() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("login.html"), "login");

    restructure_ui_folder_with(&root, FolderAccess::ReadOnly).expect("the skip");

    assert!(root.join("login.html").exists());
}

#[test]
fn restructure_ui_folder_with_writable_restructures() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("login.html"), "login");

    restructure_ui_folder_with(&root, FolderAccess::Writable).expect("the restructure");

    assert_eq!(read_file(&root.join("login").join("index.html")), "login");
}

#[test]
fn restructure_file_leaves_a_page_that_another_process_moved() {
    let temp = temp_dir();
    let file = temp.path().join("moved.html");

    restructure_file(&file).expect("a missing page is not an error");

    assert!(!temp.path().join("moved").join("index.html").exists());
}

#[test]
fn restructure_file_reports_a_target_folder_that_blocks_the_page() {
    let temp = temp_dir();
    let file = temp.path().join("page.html");
    write_file(&file, "page");
    make_dir(&temp.path().join("page").join("index.html"));

    let outcome = restructure_file(&file);

    assert!(matches!(outcome, Err(AppSetupError::Io { .. })));
    assert!(file.exists(), "the rejected page stays where it was");
}

#[test]
fn restructure_file_ignores_a_name_that_is_not_utf8() {
    let temp = temp_dir();
    let file = temp
        .path()
        .join(OsString::from_vec(b"bad\xff.html".to_vec()));
    write_file(&file, "page");

    restructure_file(&file).expect("the page is left alone");

    assert!(file.exists());
}

#[test]
fn rewrite_root_path_rewrites_every_text_file() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    let nested = root.join("nested");
    make_dir(&nested);
    write_file(
        &root.join("index.html"),
        &format!("src={ASSET_PREFIX}/_next and {UI_CONFIG}"),
    );
    write_file(&nested.join("page.html"), &format!("href={ASSET_PREFIX}/x"));
    fs::write(root.join("logo.png"), ASSET_PREFIX.as_bytes()).expect("the binary file");

    rewrite_root_path(&root, "/proxy/ui");

    assert_eq!(
        read_file(&root.join("index.html")),
        "src=/proxy/ui/_next and /proxy/ui/.well-known/litellm-ui-config"
    );
    assert_eq!(read_file(&nested.join("page.html")), "href=/proxy/ui/x");
    assert_eq!(
        fs::read(root.join("logo.png")).expect("the binary file"),
        ASSET_PREFIX.as_bytes()
    );
}

#[test]
fn rewrite_root_path_skips_the_empty_and_root_prefixes() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    let page = root.join("index.html");
    write_file(&page, ASSET_PREFIX);

    rewrite_root_path(&root, "");
    assert_eq!(read_file(&page), ASSET_PREFIX);
    rewrite_root_path(&root, "/");
    assert_eq!(read_file(&page), ASSET_PREFIX);
}

#[test]
fn rewrite_root_path_with_read_only_changes_nothing() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("index.html"), ASSET_PREFIX);

    rewrite_root_path_with(&root, "/proxy", FolderAccess::ReadOnly);

    assert_eq!(read_file(&root.join("index.html")), ASSET_PREFIX);
}

#[test]
fn rewrite_root_path_with_writable_rewrites() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    write_file(&root.join("index.html"), ASSET_PREFIX);

    rewrite_root_path_with(&root, "/proxy", FolderAccess::Writable);

    assert_eq!(read_file(&root.join("index.html")), "/proxy");
}

#[test]
fn rewrite_root_path_does_not_descend_into_a_symlinked_folder() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    let shared = temp.path().join("shared");
    make_dir(&root);
    make_dir(&shared);
    write_file(&shared.join("page.html"), ASSET_PREFIX);
    symlink(&shared, root.join("linked")).expect("the symlink");

    rewrite_root_path(&root, "/proxy");

    assert_eq!(read_file(&shared.join("page.html")), ASSET_PREFIX);
}

#[test]
fn rewrite_root_path_leaves_a_file_that_is_not_utf8() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    let page = root.join("binary.html");
    fs::write(&page, b"\xff/litellm-asset-prefix").expect("the raw file");

    rewrite_root_path(&root, "/proxy");

    assert_eq!(
        fs::read(&page).expect("the raw file").as_slice(),
        b"\xff/litellm-asset-prefix"
    );
}

#[test]
fn rewrite_root_path_ignores_a_name_that_is_not_utf8() {
    let temp = temp_dir();
    let root = temp.path().join("ui");
    make_dir(&root);
    let page = root.join(OsString::from_vec(b"raw\xff.txt".to_vec()));
    write_file(&page, ASSET_PREFIX);

    rewrite_root_path(&root, "/proxy");

    assert_eq!(read_file(&page), ASSET_PREFIX);
}
