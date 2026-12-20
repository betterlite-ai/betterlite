#![cfg(test)]

use super::failure_key;

#[test]
fn queue_failures_keep_the_team_and_logged_key_metadata() {
    let data = serde_json::from_str(
        r#"{
        "metadata":{"user_api_key_team_id":"account","user_api_key_metadata":{"region":"west"}}
    }"#,
    )
    .unwrap();
    let key = failure_key(&data);
    assert_eq!(
        key.request_route.as_deref(),
        Some("/queue/chat/completions")
    );
    assert_eq!(key.team_id.as_deref(), Some("account"));
    assert_eq!(key.logged_key_metadata.get("region").unwrap(), "west");
}
