use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use serde_json::json;

use super::support::{Harness, HarnessParts, admin, post, post_raw, test, viewer};

fn issue(body: &JsonValue) -> &JsonValue {
    &body["detail"][0]
}

#[tokio::test]
async fn an_empty_body_is_a_missing_body_issue() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = post_raw(&harness, admin(), Vec::new()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&body)["type"], "missing");
    assert_eq!(issue(&body)["loc"], json!(["body"]));
    assert_eq!(issue(&body)["msg"], "Field required");
    assert_eq!(harness.database.as_ref().unwrap().written().len(), 0);
}

#[tokio::test]
async fn invalid_json_is_a_json_invalid_issue() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = post_raw(&harness, admin(), b"{not json".to_vec()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&body)["type"], "json_invalid");
    assert_eq!(issue(&body)["loc"], json!(["body"]));
    assert_eq!(issue(&body)["msg"], "JSON decode error");
}

#[tokio::test]
async fn a_body_without_settings_is_a_missing_settings_issue() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({"host": "redis-a"});
    let (status, answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "missing");
    assert_eq!(issue(&answer)["loc"], json!(["body", "settings"]));
    assert_eq!(issue(&answer)["msg"], "Field required");
}

#[tokio::test]
async fn a_null_settings_block_is_a_dict_type_issue() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({"settings": null});
    let (status, answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "dict_type");
    assert_eq!(issue(&answer)["loc"], json!(["body", "settings"]));
    assert_eq!(issue(&answer)["msg"], "Input should be a valid dictionary");
}

#[tokio::test]
async fn a_non_object_body_is_a_model_attributes_issue() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!([1, 2, 3]);
    let (status, answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "model_attributes_type");
    assert_eq!(issue(&answer)["loc"], json!(["body"]));
    assert_eq!(
        issue(&answer)["msg"],
        "Input should be a valid dictionary or object to extract fields from"
    );
}

#[tokio::test]
async fn the_connection_test_decodes_the_same_body() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({"settings": []});
    let (status, answer) = test(&harness, admin(), Some(&body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "dict_type");
    assert_eq!(issue(&answer)["loc"], json!(["body", "settings"]));
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn the_connection_test_requires_a_settings_key() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({});
    let (status, answer) = test(&harness, admin(), Some(&body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "missing");
    assert_eq!(issue(&answer)["loc"], json!(["body", "settings"]));
}

#[tokio::test]
async fn a_string_settings_block_is_a_dict_type_issue() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({"settings": "redis://host"});
    let (status, answer) = test(&harness, admin(), Some(&body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "dict_type");
}

#[tokio::test]
async fn body_validation_runs_before_the_proxy_admin_check() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({});
    let (status, answer) = post(&harness, viewer(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "missing");
}

// FastAPI validates the request model before the handler's proxy-admin check on this route too.
#[tokio::test]
async fn the_connection_test_validates_the_body_before_the_proxy_admin_check() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({});
    let (status, answer) = test(&harness, viewer(), Some(&body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "missing");
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn the_save_path_reads_the_same_decoder() {
    let harness = Harness::start(HarnessParts::default());
    let body = json!({"settings": 7});
    let (status, answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(issue(&answer)["type"], "dict_type");
    assert_eq!(answer["detail"][0]["loc"], json!(["body", "settings"]));
}
