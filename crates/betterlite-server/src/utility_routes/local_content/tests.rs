#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http::user_url::validate::UserUrlPolicySource as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use serde_json::json;

use super::image_fetcher;
use crate::routes::tests::state_for;
use crate::state::user_url_policy::live_policy;

const PNG: &str = "png";

fn loaded(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

#[tokio::test]
async fn db_override_user_url_allowed_hosts() {
    let state = state_for(&loaded(""));
    let fetcher = image_fetcher(&state).unwrap();
    let upstream = serve(
        reply("200 OK", &[("content-type", "image/png")], PNG),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://127.0.0.1:{}/cat.png", upstream.address.port());
    let refused = fetcher.convert(&url).await.unwrap_err();
    assert!(matches!(refused, ImageFetchError::Rejected { .. }));
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides
        .set_user_url_allowed_hosts(json!(["127.0.0.1"]))
        .unwrap();
    let localhost = format!("http://localhost:{}/cat.png", upstream.address.port());
    let still_refused = fetcher.convert(&localhost).await.unwrap_err();
    assert!(matches!(still_refused, ImageFetchError::Rejected { .. }));
    let fetched = fetcher.convert(&url).await.unwrap();
    assert!(fetched.starts_with("data:image/png;base64,"));
    assert!(
        live_policy(&state.shared, &state.config)
            .current()
            .user_url_validation
    );
}

#[tokio::test]
async fn db_override_user_url_validation() {
    let state = state_for(&loaded(
        "litellm_settings:\n  user_url_allowed_hosts: [\"kept.test\"]\n",
    ));
    let fetcher = image_fetcher(&state).unwrap();
    let upstream = serve(
        reply("200 OK", &[("content-type", "image/png")], PNG),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://127.0.0.1:{}/cat.png", upstream.address.port());
    let refused = fetcher.convert(&url).await.unwrap_err();
    assert!(matches!(refused, ImageFetchError::Rejected { .. }));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    let fetched = fetcher.convert(&url).await.unwrap();
    assert!(fetched.starts_with("data:image/png;base64,"));
    let policy = live_policy(&state.shared, &state.config).current();
    assert_eq!(policy.user_url_allowed_hosts, ["kept.test"]);
}
