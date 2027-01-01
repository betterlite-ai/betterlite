#![cfg(test)]

use super::Providers;
use crate::runner::websocket::compare_provider;
use crate::websocket_driver::provider::ProviderObservation;
use crate::websocket_oracle::{WebSocketBounds, WebSocketCase};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use tempfile::tempdir;

const LIVE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/cases/api/studio/live-deferred-setup.yaml"
));
const RESPONSES: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/cases/websocket/responses-ws-auth/query-model-skips-first-auth.yaml"
));

async fn secure_config(input: &str) -> (WebSocketCase, WebSocketCase, String) {
    let case: WebSocketCase = serde_saphyr::from_str(input).unwrap();
    let providers = Providers::prepare(&case, &WebSocketBounds::default())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let secure = SocketAddr::from((Ipv4Addr::LOCALHOST, 9443));
    let path = providers.config_path(dir.path(), secure, "", None).unwrap();
    assert_eq!(providers.first.cancel().await.unwrap(), 0);
    (case, providers.script, fs::read_to_string(path).unwrap())
}

#[tokio::test]
async fn live_uses_secure_provider_and_separate_setup() {
    let (case, script, config) = secure_config(LIVE).await;
    assert!(config.contains("api_base: https://127.0.0.1:9443"));
    assert_ne!(script.frames, case.frames);
    assert_eq!(script.frames, case.input.frames);
}

#[tokio::test]
async fn responses_keeps_secure_base_and_rewritten_first_frame() {
    let (case, script, config) = secure_config(RESPONSES).await;
    assert!(config.contains("api_base: https://127.0.0.1:9443/v1"));
    let mut frames = case.frames.clone();
    let first = frames.first_mut().unwrap();
    assert_ne!(first.text, case.expected_upstream_first_text);
    first.text = case.expected_upstream_first_text;
    let record = ProviderObservation {
        connection_count: 1,
        request_uri: "/v1/responses?model=gpt-4o".to_owned(),
        authorization: Some("Bearer sk-provider".to_owned()),
        frames,
        close: case.close,
    };
    assert!(!compare_provider(&script, Some(record)).unwrap());
}
