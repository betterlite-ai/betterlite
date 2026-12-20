use betterlite_config::sections::settings::JsonValue;

use super::super::metadata::router_request_metadata;
use super::support::auth;

fn metadata_value(auth_source: &str) -> JsonValue {
    let auth = auth(auth_source);
    let metadata = router_request_metadata(&auth).unwrap();
    serde_json::to_value(&metadata).unwrap()
}

#[test]
fn router_request_metadata_writes_the_key_facts_into_the_bucket() {
    let value = metadata_value(
        r#"{
            "api_key": "sk-secret",
            "user_id": "user-1",
            "key_alias": "alias-1",
            "team_id": "team-1"
        }"#,
    );
    assert_eq!(
        value
            .get("user_api_key_user_id")
            .and_then(JsonValue::as_str),
        Some("user-1")
    );
    assert_eq!(
        value.get("user_api_key_alias").and_then(JsonValue::as_str),
        Some("alias-1")
    );
    assert_eq!(
        value
            .get("user_api_key_team_id")
            .and_then(JsonValue::as_str),
        Some("team-1")
    );
    assert!(value.get("litellm_metadata").is_none());
}

#[test]
fn router_request_metadata_writes_the_hash_budget_and_auth_metadata() {
    let value = metadata_value(
        r#"{
            "api_key": "sk-secret",
            "user_id": "user-1",
            "end_user_max_budget": 12.5
        }"#,
    );
    assert!(
        value
            .get("user_api_key_hash")
            .and_then(JsonValue::as_str)
            .is_some()
    );
    assert_eq!(
        value
            .get("user_api_end_user_max_budget")
            .and_then(JsonValue::as_f64),
        Some(12.5_f64)
    );
    assert!(
        value
            .get("user_api_key_auth_metadata")
            .is_some_and(JsonValue::is_object)
    );
}

#[test]
fn router_request_metadata_always_writes_the_agent_id_slot() {
    let value = metadata_value(r#"{"api_key": "sk-secret", "user_id": "user-1"}"#);
    assert_eq!(value.get("agent_id"), Some(&JsonValue::Null));
    assert_eq!(
        value.get("user_api_end_user_max_budget"),
        Some(&JsonValue::Null)
    );
}

#[test]
fn router_request_metadata_carries_the_keys_own_metadata() {
    let value = metadata_value(
        r#"{
            "api_key": "sk-secret",
            "user_id": "user-1",
            "agent_id": "agent-1",
            "metadata": {"team": "alpha", "logging": [{"callback": "x"}]}
        }"#,
    );
    assert_eq!(
        value.get("agent_id").and_then(JsonValue::as_str),
        Some("agent-1")
    );
    let own = value
        .get("user_api_key_auth_metadata")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(own.get("team").and_then(JsonValue::as_str), Some("alpha"));
    assert!(!own.contains_key("logging"));
}
