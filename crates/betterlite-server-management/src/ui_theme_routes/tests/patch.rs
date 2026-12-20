use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{
    Harness, audits, config_with_theme, environment_saves, harness, json, object, patch_theme,
    saved_configs, send, setup,
};
use crate::ui_theme_routes::error::STORAGE_DISABLED;
use crate::ui_theme_routes::ports::{ConfigOverlayPortError, ThemeStorageError};

async fn runtime_values(harness: &Harness) -> BTreeMap<String, String> {
    harness.state.environment.lock().await.snapshot().values
}

fn internal_error() -> JsonValue {
    json(r#"{"error": {"message": "Internal server error", "type": "internal_server_error"}}"#)
}

fn supplied_environment_saves() -> BTreeMap<String, Option<String>> {
    BTreeMap::from([
        (
            "LITELLM_FAVICON_URL".to_owned(),
            Some("https://cdn.example.com/favicon.ico".to_owned()),
        ),
        (
            "UI_LOGO_PATH".to_owned(),
            Some("https://cdn.example.com/logo.png".to_owned()),
        ),
        ("UI_LOGO_PATH_DARK".to_owned(), None),
    ])
}

const SUPPLIED_THEME: &str = r#"{"logo_url":"https://cdn.example.com/logo.png","logo_url_dark":null,"favicon_url":"https://cdn.example.com/favicon.ico"}"#;

#[tokio::test]
async fn saves_the_supplied_theme() {
    let harness = harness(config_with_theme(
        r#"{"favicon_url": "https://old.example.com/favicon.ico"}"#,
    ));
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(SUPPLIED_THEME, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "UI theme settings updated successfully.");
    assert_eq!(body["status"], "success");
    assert_eq!(
        body["theme_config"],
        json(
            r#"{
                "logo_url": "https://cdn.example.com/logo.png",
                "favicon_url": "https://cdn.example.com/favicon.ico"
            }"#
        )
    );
    let saved = saved_configs(&harness.storage);
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0]["litellm_settings"]["ui_theme_config"],
        body["theme_config"]
    );
}

#[tokio::test]
async fn publishes_the_environment_and_the_audit() {
    let mut case = config_with_theme(r#"{"favicon_url": "https://old.example.com/favicon.ico"}"#);
    case.boot.insert(
        "LITELLM_FAVICON_URL".to_owned(),
        "https://old.example.com/favicon.ico".to_owned(),
    );
    case.boot.insert(
        "UI_LOGO_PATH_DARK".to_owned(),
        "https://old.example.com/dark.png".to_owned(),
    );
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(SUPPLIED_THEME, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saves = environment_saves(&harness.storage);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0], supplied_environment_saves());
    let runtime = runtime_values(&harness).await;
    assert_eq!(
        runtime.get("UI_LOGO_PATH"),
        Some(&"https://cdn.example.com/logo.png".to_owned())
    );
    assert!(!runtime.contains_key("UI_LOGO_PATH_DARK"));
    let audit = audits(&harness.audit);
    assert_eq!(audit.len(), 1);
    assert_eq!(
        audit[0].before,
        Some(json(
            r#"{"favicon_url": "https://old.example.com/favicon.ico"}"#
        ))
    );
    assert_eq!(audit[0].after, body["theme_config"]);
    assert_eq!(audit[0].user_id.as_deref(), Some("theme-admin"));
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn clears_null_blank_and_whitespace_environment_values() {
    let mut case = config_with_theme("{}");
    case.boot.insert(
        "LITELLM_FAVICON_URL".to_owned(),
        "https://old.example.com/favicon.ico".to_owned(),
    );
    case.boot.insert(
        "UI_LOGO_PATH".to_owned(),
        "https://old.example.com/logo.png".to_owned(),
    );
    case.boot.insert(
        "UI_LOGO_PATH_DARK".to_owned(),
        "https://old.example.com/dark.png".to_owned(),
    );
    let harness = harness(case);
    let input = r#"{"logo_url":null,"logo_url_dark":"","favicon_url":"   "}"#;
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(input, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["theme_config"],
        json(r#"{"logo_url_dark": "", "favicon_url": "   "}"#)
    );
    let saves = environment_saves(&harness.storage);
    assert_eq!(
        saves[0],
        BTreeMap::from([
            ("LITELLM_FAVICON_URL".to_owned(), None),
            ("UI_LOGO_PATH".to_owned(), None),
            ("UI_LOGO_PATH_DARK".to_owned(), None),
        ])
    );
    let runtime = runtime_values(&harness).await;
    assert!(!runtime.contains_key("LITELLM_FAVICON_URL"));
    assert!(!runtime.contains_key("UI_LOGO_PATH"));
    assert!(!runtime.contains_key("UI_LOGO_PATH_DARK"));
}

#[tokio::test]
async fn saves_only_the_owned_environment_names() {
    let case = setup(json(
        r#"{
            "environment_variables": {"OTHER_VAR": "keep"},
            "litellm_settings": {
                "num_retries": 2,
                "ui_theme_config": {"logo_url": "https://old.example.com/logo.png"}
            }
        }"#,
    ));
    let harness = harness(case);
    let input = r#"{"logo_url":"https://cdn.example.com/logo.png","logo_url_dark":"https://cdn.example.com/dark.png","favicon_url":"https://cdn.example.com/favicon.ico"}"#;
    let (status, _body) = send(
        harness.keyed.clone(),
        patch_theme(input, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let published = environment_saves(&harness.storage);
    assert_eq!(
        published[0].keys().map(String::as_str).collect::<Vec<_>>(),
        ["LITELLM_FAVICON_URL", "UI_LOGO_PATH", "UI_LOGO_PATH_DARK"]
    );
    let saved = saved_configs(&harness.storage);
    assert_eq!(
        saved[0]["environment_variables"],
        json(r#"{"OTHER_VAR": "keep"}"#)
    );
    assert_eq!(saved[0]["litellm_settings"]["num_retries"], 2_usize);
}

#[tokio::test]
async fn rejects_a_local_path_before_the_storage_guard() {
    let mut case = setup(json("{}"));
    case.storage_enabled = false;
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(r#"{"logo_url":"/etc/passwd"}"#, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "Invalid logo_url: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
    );
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 0);
    assert!(saved_configs(&harness.storage).is_empty());
    assert!(environment_saves(&harness.storage).is_empty());
    assert!(audits(&harness.audit).is_empty());
}

#[rstest]
#[case::local_path("/etc/passwd")]
#[case::file_scheme("file:///etc/passwd")]
#[case::ftp_scheme("ftp://example.com/logo.png")]
#[case::protocol_relative("//cdn.example.com/logo.png")]
#[case::empty_host("https:///logo.png")]
#[case::no_scheme("cdn.example.com/logo.png")]
#[tokio::test]
async fn rejects_non_http_schemes_and_urls_without_hosts(#[case] value: &str) {
    let harness = harness(setup(json("{}")));
    let input = format!(r#"{{"logo_url":"{value}"}}"#);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(&input, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
    assert_eq!(
        body["detail"]["error"],
        "Invalid logo_url: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed.",
        "{value}"
    );
}

#[tokio::test]
async fn names_the_field_it_rejects() {
    let harness = harness(setup(json("{}")));
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":null,"favicon_url":"file:///etc/passwd"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "Invalid favicon_url: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
    );
}

#[tokio::test]
async fn requires_store_model_in_db() {
    let mut case = setup(json("{}"));
    case.storage_enabled = false;
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], STORAGE_DISABLED);
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 0);
    assert!(saved_configs(&harness.storage).is_empty());
}

#[tokio::test]
async fn creates_litellm_settings_when_absent() {
    let harness = harness(setup(json(r#"{"general_settings": {"num_retries": 3}}"#)));
    let (status, _body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saved = saved_configs(&harness.storage);
    assert_eq!(
        saved[0]["litellm_settings"]["ui_theme_config"],
        json(r#"{"logo_url": "https://cdn.example.com/logo.png"}"#)
    );
    assert_eq!(saved[0]["general_settings"], json(r#"{"num_retries": 3}"#));
}

#[tokio::test]
async fn reports_litellm_settings_that_is_not_an_object() {
    let harness = harness(setup(json(r#"{"litellm_settings": "oops"}"#)));
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_error());
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 1);
    assert!(saved_configs(&harness.storage).is_empty());
    assert!(environment_saves(&harness.storage).is_empty());
    assert!(audits(&harness.audit).is_empty());
}

#[tokio::test]
async fn replaces_a_malformed_stored_theme_without_reading_it() {
    let harness = harness(config_with_theme(r#""oops""#));
    let (status, _body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let audit = audits(&harness.audit);
    assert_eq!(audit[0].before, Some(json(r#""oops""#)));
}

#[tokio::test]
async fn normalizes_a_null_baseline_section() {
    let mut case = setup(json("{}"));
    case.baseline = Some(object(json(
        r#"{"litellm_settings": null, "general_settings": {"num_retries": 3}}"#,
    )));
    let harness = harness(case);
    let (status, _body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let baselines = harness.storage.baselines.lock().expect("the baseline lock");
    assert_eq!(
        baselines[0].as_ref().expect("a baseline")["litellm_settings"],
        json("{}")
    );
}

#[tokio::test]
async fn keeps_runtime_changes_when_the_config_save_fails() {
    let mut case = setup(json("{}"));
    case.config_error = Some(ThemeStorageError::Save);
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, internal_error());
    let runtime = runtime_values(&harness).await;
    assert_eq!(
        runtime.get("UI_LOGO_PATH"),
        Some(&"https://cdn.example.com/logo.png".to_owned())
    );
    assert_eq!(saved_configs(&harness.storage).len(), 1);
    assert!(environment_saves(&harness.storage).is_empty());
    assert!(audits(&harness.audit).is_empty());
}

#[tokio::test]
async fn keeps_the_saved_config_when_the_environment_save_fails() {
    let mut case = setup(json("{}"));
    case.environment_error = Some(ThemeStorageError::DatabaseUnavailable);
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["type"], "no_db_connection");
    assert_eq!(saved_configs(&harness.storage).len(), 1);
    assert!(audits(&harness.audit).is_empty());
}

#[tokio::test]
async fn reload_database_unavailable_patch_writes_nothing() {
    let mut case = setup(json("{}"));
    case.overlay_error = Some(ConfigOverlayPortError::DatabaseUnavailable);
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["type"], "no_db_connection");
    assert!(saved_configs(&harness.storage).is_empty());
    assert!(environment_saves(&harness.storage).is_empty());
    assert!(audits(&harness.audit).is_empty());
    assert!(runtime_values(&harness).await.is_empty());
}

#[rstest]
#[case::reload(ConfigOverlayPortError::Reload)]
#[case::pass_through(ConfigOverlayPortError::PassThrough)]
#[tokio::test]
async fn reload_failure_patch_writes_nothing(#[case] error: ConfigOverlayPortError) {
    let mut case = setup(json("{}"));
    case.overlay_error = Some(error);
    let harness = harness(case);
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png"}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error:?}");
    assert_eq!(body, internal_error(), "{error:?}");
    assert!(saved_configs(&harness.storage).is_empty(), "{error:?}");
    assert!(environment_saves(&harness.storage).is_empty(), "{error:?}");
    assert!(audits(&harness.audit).is_empty(), "{error:?}");
}

#[tokio::test]
async fn without_a_caller_is_unauthorized() {
    let harness = harness(setup(json("{}")));
    let (status, body) = send(harness.keyed.clone(), patch_theme("{}", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json(r#"{"detail": "Authentication required"}"#));
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn accepts_a_non_admin_caller() {
    let malformed = harness(setup(json("{}")));
    let (malformed_status, _malformed_body) = send(
        malformed.keyed.clone(),
        patch_theme("", Some("internal_user")),
    )
    .await;
    assert_eq!(malformed_status, StatusCode::UNPROCESSABLE_ENTITY);
    let valid = harness(setup(json("{}")));
    let (valid_status, _valid_body) = send(
        valid.keyed.clone(),
        patch_theme("{}", Some("internal_user")),
    )
    .await;
    assert_eq!(valid_status, StatusCode::OK);
}

#[tokio::test]
async fn rejects_a_non_string_field() {
    let harness = harness(setup(json("{}")));
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(r#"{"logo_url":5}"#, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "string_type");
    assert_eq!(body["detail"][0]["msg"], "Input should be a valid string");
    assert_eq!(body["detail"][0]["loc"], json(r#"["body", "logo_url"]"#));
    assert_eq!(harness.overlay.reloads.load(Ordering::Relaxed), 0);
    assert!(saved_configs(&harness.storage).is_empty());
}

#[rstest]
#[case::missing("", "missing", "Field required")]
#[case::truncated("{", "json_invalid", "JSON decode error")]
#[case::null(
    "null",
    "model_attributes_type",
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::array(
    "[1]",
    "model_attributes_type",
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::number(
    "5",
    "model_attributes_type",
    "Input should be a valid dictionary or object to extract fields from"
)]
#[case::string(
    "\"x\"",
    "model_attributes_type",
    "Input should be a valid dictionary or object to extract fields from"
)]
#[tokio::test]
async fn rejects_malformed_json_and_non_objects(
    #[case] input: &str,
    #[case] kind: &str,
    #[case] message: &str,
) {
    let harness = harness(setup(json("{}")));
    let (status, body) = send(
        harness.keyed.clone(),
        patch_theme(input, Some("proxy_admin")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{input}");
    assert_eq!(body["detail"][0]["type"], kind, "{input}");
    assert_eq!(body["detail"][0]["msg"], message, "{input}");
    assert_eq!(body["detail"][0]["loc"], json(r#"["body"]"#), "{input}");
    assert_eq!(
        harness.overlay.reloads.load(Ordering::Relaxed),
        0,
        "{input}"
    );
}

#[tokio::test]
async fn ignores_unknown_fields() {
    let harness = harness(setup(json("{}")));
    let (status, _body) = send(
        harness.keyed.clone(),
        patch_theme(
            r#"{"logo_url":"https://cdn.example.com/logo.png","unknown":1}"#,
            Some("proxy_admin"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let saved = saved_configs(&harness.storage);
    assert_eq!(
        saved[0]["litellm_settings"]["ui_theme_config"],
        json(r#"{"logo_url": "https://cdn.example.com/logo.png"}"#)
    );
}
