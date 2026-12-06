use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_config::credentials::CredentialItem;
use serde::Deserialize;
use serde_json::{Value, json};

use super::support::{authenticated, body_json, send};
use super::testing::{default_parts, harness, harness_with};
use crate::passthrough_common_routes::helpers::CURSOR_MISSING_KEY;

#[derive(Deserialize)]
struct DetailEnvelope {
    detail: String,
}

fn cursor_item(values: Value) -> CredentialItem {
    let payload = json!({
        "credential_name": "cursor-credential",
        "credential_info": {"custom_llm_provider": "cursor"},
        "credential_values": values,
    });
    let item: CredentialItem =
        serde_json::from_value(payload).expect("the cursor credential item builds");
    item
}

fn other_item(values: Value) -> CredentialItem {
    let payload = json!({
        "credential_name": "other-credential",
        "credential_info": {"custom_llm_provider": "openai"},
        "credential_values": values,
    });
    let item: CredentialItem =
        serde_json::from_value(payload).expect("the other credential item builds");
    item
}

fn authorization(headers: &BTreeMap<String, String>) -> Option<&str> {
    headers.get("authorization").map(String::as_str)
}

#[tokio::test]
async fn cursor_environment_key_becomes_basic_auth() {
    let harness = harness(&[("CURSOR_API_KEY", "sk-cursor")]);
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://api.cursor.com/v0/agents");
    assert_eq!(calls[0].provider.as_deref(), Some("cursor"));
    assert!(!calls[0].streaming);
    assert_eq!(
        authorization(&calls[0].headers),
        Some("Basic c2stY3Vyc29yOg==")
    );
}

#[tokio::test]
async fn cursor_environment_key_wins_over_the_list() {
    let harness = harness_with(
        &[("CURSOR_API_KEY", "sk-cursor")],
        default_parts(),
        vec![cursor_item(json!({"api_key": "list-key"}))],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0].headers),
        Some("Basic c2stY3Vyc29yOg==")
    );
}

#[tokio::test]
async fn cursor_list_key_and_base_are_used() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![
            other_item(json!({"api_key": "other-key", "api_base": "https://other.example"})),
            cursor_item(json!({"api_key": "list-key", "api_base": "https://cursor.example"})),
        ],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://cursor.example/v0/agents");
    assert_eq!(authorization(&calls[0].headers), Some("Basic bGlzdC1rZXk6"));
}

#[tokio::test]
async fn cursor_first_cursor_entry_without_a_key_is_401() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![
            cursor_item(json!({})),
            cursor_item(json!({"api_key": "later-key"})),
        ],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: DetailEnvelope = body_json(response).await;
    assert_eq!(body.detail, CURSOR_MISSING_KEY);
    assert!(harness.parts.targets.seen().is_empty());
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn cursor_other_provider_base_is_ignored() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![
            other_item(json!({"api_key": "other-key", "api_base": "https://other.example"})),
            cursor_item(json!({"api_key": "list-key"})),
        ],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://api.cursor.com/v0/agents"
    );
}

#[tokio::test]
async fn cursor_empty_list_key_still_authorizes() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![cursor_item(json!({"api_key": ""}))],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0].headers),
        Some("Basic Og==")
    );
}

#[tokio::test]
async fn cursor_empty_list_base_keeps_the_base() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![cursor_item(json!({"api_key": "list-key", "api_base": ""}))],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://api.cursor.com/v0/agents"
    );
}

#[tokio::test]
async fn cursor_missing_key_is_401_with_the_message() {
    let harness = harness(&[]);
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: DetailEnvelope = body_json(response).await;
    assert_eq!(body.detail, CURSOR_MISSING_KEY);
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn cursor_reads_the_configured_base() {
    let harness = harness(&[
        ("CURSOR_API_KEY", "sk-cursor"),
        ("CURSOR_API_BASE", "https://cursor.example"),
    ]);
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://cursor.example/v0/agents"
    );
}

#[tokio::test]
async fn cursor_non_string_key_is_ignored() {
    let harness = harness_with(
        &[],
        default_parts(),
        vec![cursor_item(json!({"api_key": 42}))],
    );
    let response = send(harness.router(), authenticated("GET", "/cursor/v0/agents")).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: DetailEnvelope = body_json(response).await;
    assert_eq!(body.detail, CURSOR_MISSING_KEY);
}
