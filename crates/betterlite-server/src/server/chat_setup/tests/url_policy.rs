#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::gigachat_chat::config::GigachatImageUploader as _;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_provider::regional_host_dispatch::gigachat::GigachatFilesSettings;
use serde_json::json;

use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_fetcher;

fn image() -> Serving {
    serve(
        reply("200 OK", &[("content-type", "image/png")], "abc"),
        Duration::ZERO,
    )
    .unwrap()
}

#[tokio::test]
async fn db_override_user_url_allowed_hosts() {
    let mut config = empty_config();
    config.sections.user_url_policy.user_url_allowed_hosts = vec!["other.test".to_owned()];
    let state = state_for(&config);
    let fetcher = &state.anthropic_runtime.runtime.as_ref().unwrap().fetcher;
    let server = image();
    let url = format!("http://{}/image.png", server.address);
    assert!(matches!(
        fetcher.convert(&url).await,
        Err(ImageFetchError::Rejected { .. })
    ));
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides
        .set_user_url_allowed_hosts(json!([server.address.to_string()]))
        .unwrap();
    assert_eq!(
        fetcher.convert(&url).await.unwrap(),
        "data:image/png;base64,YWJj"
    );
    server.finish().unwrap();
    overrides.set_user_url_allowed_hosts(json!([])).unwrap();
    assert!(matches!(
        fetcher.convert(&format!("{url}?second")).await,
        Err(ImageFetchError::Rejected { .. })
    ));
}

#[tokio::test]
async fn db_override_user_url_validation() {
    let state = state_for(&empty_config());
    let fetcher = &state.self_hosted_runtime.runtime.as_ref().unwrap().fetcher;
    let server = image();
    let url = format!("http://{}/image.png", server.address);
    assert!(matches!(
        fetcher.convert(&url).await,
        Err(ImageFetchError::Rejected { .. })
    ));
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set_user_url_validation(false);
    assert_eq!(
        fetcher.convert(&url).await.unwrap(),
        "data:image/png;base64,YWJj"
    );
    server.finish().unwrap();
    overrides.set_user_url_validation(true);
    assert!(matches!(
        fetcher.convert(&format!("{url}?another")).await,
        Err(ImageFetchError::Rejected { .. })
    ));
}

#[tokio::test]
async fn db_override_user_url_allowed_hosts_vertex_chat() {
    let state = state_for(&empty_config());
    let fetcher = chat_fetcher(&state.config, &state.executor.client, &state.shared).unwrap();
    let server = image();
    let url = format!("http://{}/vertex.png", server.address);
    assert!(matches!(
        fetcher.convert(&url).await,
        Err(ImageFetchError::Rejected { .. })
    ));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_allowed_hosts(json!(["127.0.0.1"]))
        .unwrap();
    assert_eq!(
        fetcher.convert(&url).await.unwrap(),
        "data:image/png;base64,YWJj"
    );
    server.finish().unwrap();
}

#[tokio::test]
async fn db_override_user_url_validation_cached_uploader() {
    let state = state_for(&empty_config());
    let runtime = state.regional_runtime.runtime.as_ref().unwrap();
    let settings = GigachatFilesSettings {
        api_base: None,
        api_base_env: None,
        credentials: None,
    };
    let uploader = runtime.uploader("chat", &settings);
    // Stop at the download so the test never needs a GigaChat token or upload endpoint.
    let blocked = serve(reply("404 Not Found", &[], ""), Duration::ZERO).unwrap();
    assert_eq!(
        uploader
            .upload(&format!("http://{}/blocked", blocked.address))
            .await,
        None
    );
    assert!(matches!(blocked.finish(), Err(FixtureError::NoRequest)));
    let server = serve(reply("404 Not Found", &[], ""), Duration::ZERO).unwrap();
    let url = format!("http://{}/gigachat.png", server.address);
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    let cached = runtime.uploader("chat", &settings);
    assert!(Arc::ptr_eq(&uploader, &cached));
    assert_eq!(cached.upload(&url).await, None);
    assert_eq!(server.finish().unwrap().line, "GET /gigachat.png HTTP/1.1");
}
