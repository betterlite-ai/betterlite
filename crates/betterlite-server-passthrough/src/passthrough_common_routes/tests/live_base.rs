#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;

use super::support::{authenticated, send};
use super::testing::{default_parts, harness_with_credentials};
use crate::passthrough_openai_routes::tests::testing::{
    credentials_with_secrets, environment_map, environment_secrets, manager_secrets,
};

#[tokio::test]
async fn live_base_reads_cohere_from_the_map_per_call() {
    let environment = environment_map(&[("COHERE_API_KEY", "cohere-upstream")]);
    let router = credentials_with_secrets(environment_secrets(Arc::clone(&environment)));
    let harness = harness_with_credentials(router, default_parts(), Vec::new());
    environment.lock().await.insert(
        "COHERE_API_BASE".to_owned(),
        "https://cohere.first.example".to_owned(),
    );
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://cohere.first.example/v1/chat"
    );
    environment.lock().await.insert(
        "COHERE_API_BASE".to_owned(),
        "https://cohere.second.example".to_owned(),
    );
    let second_response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(second_response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[1].target,
        "https://cohere.second.example/v1/chat"
    );
}

#[tokio::test]
async fn live_base_reads_openrouter_through_the_lookup() {
    let (secrets, manager) = manager_secrets(
        environment_map(&[("OPENROUTER_API_KEY", "openrouter-upstream")]),
        &[("OPENROUTER_API_BASE", "https://openrouter.live.example")],
    );
    let router = credentials_with_secrets(secrets);
    let harness = harness_with_credentials(router, default_parts(), Vec::new());
    let response = send(
        harness.router(),
        authenticated("POST", "/openrouter/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://openrouter.live.example/v1/chat/completions"
    );
    assert!(
        manager
            .reads()
            .iter()
            .any(|name| name == "OPENROUTER_API_BASE")
    );
}

#[tokio::test]
async fn live_base_keeps_anthropic_off_the_manager() {
    let environment = environment_map(&[
        ("ANTHROPIC_API_KEY", "anthropic-upstream"),
        ("ANTHROPIC_API_BASE", "https://map.example"),
    ]);
    let (secrets, manager) = manager_secrets(
        Arc::clone(&environment),
        &[("ANTHROPIC_API_BASE", "https://manager.example")],
    );
    let harness = harness_with_credentials(
        credentials_with_secrets(secrets),
        default_parts(),
        Vec::new(),
    );
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://map.example/v1/messages"
    );
    assert!(
        !manager
            .reads()
            .iter()
            .any(|name| name == "ANTHROPIC_API_BASE")
    );
}

#[tokio::test]
async fn live_base_anthropic_removal_falls_back_to_default() {
    let environment = environment_map(&[
        ("ANTHROPIC_API_KEY", "anthropic-upstream"),
        ("ANTHROPIC_API_BASE", "https://map.example"),
    ]);
    let (secrets, manager) = manager_secrets(
        Arc::clone(&environment),
        &[("ANTHROPIC_API_BASE", "https://manager.example")],
    );
    let harness = harness_with_credentials(
        credentials_with_secrets(secrets),
        default_parts(),
        Vec::new(),
    );
    environment.lock().await.remove("ANTHROPIC_API_BASE");
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://api.anthropic.com/v1/messages"
    );
    assert!(
        !manager
            .reads()
            .iter()
            .any(|name| name == "ANTHROPIC_API_BASE")
    );
}
