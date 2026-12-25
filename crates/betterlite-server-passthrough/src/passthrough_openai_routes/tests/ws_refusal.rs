use betterlite_config::sections::passthrough_websocket::Settings;

use super::testing::{UnreadableAllowlists, user_key};
use crate::passthrough_openai_routes::socket::AllowlistError;
use crate::passthrough_openai_routes::testing::StaticAllowlists;
use crate::passthrough_openai_routes::{
    DISABLED_WS_CLOSE_REASON, DISABLED_WS_MESSAGE, RESTRICTED_WS_CLOSE_REASON,
    RESTRICTED_WS_MESSAGE, openai_ws_refusal,
};

fn settings(enabled: bool) -> Settings {
    Settings {
        enable_websocket_passthrough: enabled,
    }
}

fn lists(entries: &[&[&str]]) -> Vec<Vec<String>> {
    entries
        .iter()
        .map(|list| list.iter().map(|model| (*model).to_owned()).collect())
        .collect()
}

#[tokio::test]
async fn ws_refusal_disabled_by_default_and_allowlists_unread() {
    let allowlists = StaticAllowlists::new(lists(&[&["gpt-4o"]]));
    let refusal = openai_ws_refusal(
        &settings(false),
        &user_key().expect("the test key builds"),
        &allowlists,
    )
    .await
    .unwrap();
    assert_eq!(
        refusal.map(|entry| (entry.close_reason, entry.message)),
        Some((DISABLED_WS_CLOSE_REASON, DISABLED_WS_MESSAGE))
    );
    assert_eq!(allowlists.calls(), 0);
}

#[tokio::test]
async fn ws_refusal_allows_all_access_names() {
    let allowlists =
        StaticAllowlists::new(lists(&[&["all-proxy-models", "all-team-models", "*"], &[]]));
    let refusal = openai_ws_refusal(
        &settings(true),
        &user_key().expect("the test key builds"),
        &allowlists,
    )
    .await
    .unwrap();
    assert_eq!(refusal, None);
    assert_eq!(allowlists.calls(), 1);
}

#[tokio::test]
async fn ws_refusal_restricts_any_other_model() {
    let allowlists = StaticAllowlists::new(lists(&[&["gpt-4o"], &["all-proxy-models"]]));
    let refusal = openai_ws_refusal(
        &settings(true),
        &user_key().expect("the test key builds"),
        &allowlists,
    )
    .await
    .unwrap();
    assert_eq!(
        refusal.map(|entry| (entry.close_reason, entry.message)),
        Some((RESTRICTED_WS_CLOSE_REASON, RESTRICTED_WS_MESSAGE))
    );
}

#[tokio::test]
async fn ws_refusal_empty_allowlists_allow_the_socket() {
    let allowlists = StaticAllowlists::new(lists(&[]));
    let refusal = openai_ws_refusal(
        &settings(true),
        &user_key().expect("the test key builds"),
        &allowlists,
    )
    .await
    .unwrap();
    assert_eq!(refusal, None);
}

#[tokio::test]
async fn ws_refusal_failed_allowlist_read_is_an_error() {
    let refusal = openai_ws_refusal(
        &settings(true),
        &user_key().expect("the test key builds"),
        &UnreadableAllowlists,
    )
    .await;
    assert!(matches!(refusal, Err(AllowlistError::SourcesUnavailable)));
}
