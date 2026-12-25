use axum::http::StatusCode;
use rstest::rstest;

use super::support::{config_with_theme, get_theme, harness, json, send, setup};
use crate::ui_theme_routes::ports::ConfigOverlayPortError;

#[tokio::test]
async fn returns_stored_values_and_hides_local_environment_paths() {
    let mut case = config_with_theme(
        r#"{"logo_url": "/srv/theme/stored.png", "logo_url_dark": "https://cdn.example.com/dark.png"}"#,
    );
    case.boot
        .insert("UI_LOGO_PATH".to_owned(), "/srv/theme/env.png".to_owned());
    case.boot.insert(
        "LITELLM_FAVICON_URL".to_owned(),
        "https://cdn.example.com/favicon.ico".to_owned(),
    );
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"],
        json(
            r#"{
                "logo_url": "/srv/theme/stored.png",
                "logo_url_dark": "https://cdn.example.com/dark.png",
                "favicon_url": "https://cdn.example.com/favicon.ico"
            }"#
        )
    );
}

#[tokio::test]
async fn falls_back_to_a_public_environment_value_for_a_blank_stored_field() {
    let mut case = config_with_theme(r#"{"logo_url": "   "}"#);
    case.boot.insert(
        "UI_LOGO_PATH".to_owned(),
        "https://cdn.example.com/logo.png".to_owned(),
    );
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"]["logo_url"],
        "https://cdn.example.com/logo.png"
    );
    assert_eq!(body["values"]["logo_url_dark"], json("null"));
}

#[tokio::test]
async fn hides_environment_paths_that_are_not_public_urls() {
    let mut case = setup(json("{}"));
    case.boot
        .insert("UI_LOGO_PATH".to_owned(), "/srv/theme/logo.png".to_owned());
    case.boot.insert(
        "UI_LOGO_PATH_DARK".to_owned(),
        "file:///srv/theme/dark.png".to_owned(),
    );
    case.boot.insert(
        "LITELLM_FAVICON_URL".to_owned(),
        "ftp://cdn.example.com/favicon.ico".to_owned(),
    );
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"],
        json(r#"{"logo_url": null, "logo_url_dark": null, "favicon_url": null}"#)
    );
}

#[tokio::test]
async fn returns_nulls_and_the_pinned_schema_for_an_absent_block() {
    let harness = harness(setup(json("{}")));
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"],
        json(r#"{"logo_url": null, "logo_url_dark": null, "favicon_url": null}"#)
    );
    assert_eq!(
        body["field_schema"],
        json(
            r#"{
                "description": "Configuration for UI theme customization",
                "properties": {
                    "logo_url": {
                        "description": "URL or path to custom logo image. Can be a local file path or HTTP/HTTPS URL",
                        "type": "string"
                    },
                    "logo_url_dark": {
                        "description": "URL or path to a custom logo image for dark mode. Can be a local file path or HTTP/HTTPS URL. Leave unset to reuse logo_url in dark mode",
                        "type": "string"
                    },
                    "favicon_url": {
                        "description": "URL to custom favicon image. Must be an HTTP/HTTPS URL to a .ico, .png, or .svg file",
                        "type": "string"
                    }
                }
            }"#
        )
    );
}

#[tokio::test]
async fn treats_a_null_litellm_settings_and_block_as_empty() {
    let null_section = harness(setup(json(r#"{"litellm_settings": null}"#)));
    let (status, body) = send(null_section.public, get_theme()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["values"]["logo_url"], json("null"));

    let null_block = harness(setup(json(
        r#"{"litellm_settings": {"ui_theme_config": null}}"#,
    )));
    let (block_status, block_body) = send(null_block.public, get_theme()).await;
    assert_eq!(block_status, StatusCode::OK);
    assert_eq!(block_body["values"]["favicon_url"], json("null"));
}

#[tokio::test]
async fn reports_a_malformed_environment_url_as_internal_error() {
    let mut case = setup(json("{}"));
    case.boot
        .insert("UI_LOGO_PATH".to_owned(), "http://[broken".to_owned());
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        json(r#"{"error": {"message": "Internal server error", "type": "internal_server_error"}}"#)
    );
}

#[tokio::test]
async fn reports_a_stored_block_that_is_not_an_object_as_internal_error() {
    let harness = harness(setup(json(
        r#"{"litellm_settings": {"ui_theme_config": "oops"}}"#,
    )));
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], "internal_server_error");
}

#[tokio::test]
async fn reload_database_unavailable_get_is_503_no_db_connection() {
    let mut case = setup(json("{}"));
    case.overlay_error = Some(ConfigOverlayPortError::DatabaseUnavailable);
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["type"], "no_db_connection");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(body["error"]["code"], "503");
}

#[rstest]
#[case::reload(ConfigOverlayPortError::Reload)]
#[case::pass_through(ConfigOverlayPortError::PassThrough)]
#[tokio::test]
async fn reload_failure_get_is_internal_error(#[case] error: ConfigOverlayPortError) {
    let mut case = setup(json("{}"));
    case.overlay_error = Some(error);
    let harness = harness(case);
    let (status, body) = send(harness.public, get_theme()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        json(r#"{"error": {"message": "Internal server error", "type": "internal_server_error"}}"#),
        "{error:?}"
    );
}
