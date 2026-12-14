#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::RuntimeOverrides;

#[rstest]
#[case::default_internal_user_params("default_internal_user_params", r#"{"max_tokens": 5}"#)]
#[case::default_team_params("default_team_params", r#"{"max_budget": 10}"#)]
#[case::public_mcp_servers("public_mcp_servers", r#"["docs"]"#)]
#[case::public_agent_groups("public_agent_groups", r#"["support"]"#)]
#[case::public_model_groups("public_model_groups", r#"["fast"]"#)]
#[case::public_model_groups_links("public_model_groups_links", r#"{"fast": "docs"}"#)]
#[case::cost_discount_config("cost_discount_config", r#"{"gpt": 0.1}"#)]
#[case::cost_margin_config("cost_margin_config", r#"{"gpt": 1.2}"#)]
#[case::block_requests_for_models_without_pricing(
    "block_requests_for_models_without_pricing",
    "true"
)]
#[case::budget_exceeded_throttle_percentage("budget_exceeded_throttle_percentage", "25")]
#[case::log_auth_failure_key_identity("log_auth_failure_key_identity", "false")]
#[case::enable_anthropic_prompt_caching("enable_anthropic_prompt_caching", "true")]
#[case::anthropic_prompt_caching_ttl("anthropic_prompt_caching_ttl", "300")]
#[case::openai_system_messages_first("openai_system_messages_first", "true")]
#[case::max_ui_session_budget("max_ui_session_budget", "12.5")]
#[case::budget_rollover("budget_rollover", "false")]
#[case::mcp_tool_search("mcp_tool_search", "true")]
#[case::turn_off_message_logging("turn_off_message_logging", "true")]
#[case::datadog_params("datadog_params", r#"{"api_key": "value"}"#)]
#[case::datadog_llm_observability_params("datadog_llm_observability_params", r#"{"site": "us5"}"#)]
#[case::newrelic_params("newrelic_params", r#"{"account_id": "12"}"#)]
#[case::pointfive_params("pointfive_params", r#""enabled""#)]
#[case::aws_sqs_callback_params("aws_sqs_callback_params", r#"{"queue_url": "q"}"#)]
fn each_safe_key_round_trips(#[case] key: &'static str, #[case] text: &str) {
    let overrides = RuntimeOverrides::default();
    let value: JsonValue = serde_json::from_str(text).unwrap();
    overrides.set(key, value.clone());
    assert_eq!(overrides.get(key), Some(value));
}

#[test]
fn a_new_store_has_no_values() {
    let overrides = RuntimeOverrides::default();
    assert_eq!(overrides.get("budget_rollover"), None);
    assert_eq!(overrides.user_url_allowed_hosts(), None);
    assert_eq!(overrides.user_url_validation(), None);
    assert_eq!(overrides.provider_url_allowed_hosts(), None);
}

#[test]
fn an_unknown_key_stays_none() {
    let overrides = RuntimeOverrides::default();
    assert_eq!(overrides.get("not_a_safe_key"), None);
    overrides.set("not_a_safe_key", JsonValue::Bool(true));
    assert_eq!(overrides.get("not_a_safe_key"), None);
}

#[test]
fn a_later_value_replaces_the_stored_one() {
    let overrides = RuntimeOverrides::default();
    overrides.set("budget_rollover", JsonValue::Bool(true));
    overrides.set("budget_rollover", JsonValue::Bool(false));
    assert_eq!(
        overrides.get("budget_rollover"),
        Some(JsonValue::Bool(false))
    );
}

#[test]
fn a_null_value_differs_from_an_absent_key() {
    let overrides = RuntimeOverrides::default();
    assert_eq!(overrides.get("budget_rollover"), None);
    overrides.set("budget_rollover", JsonValue::Null);
    assert_eq!(overrides.get("budget_rollover"), Some(JsonValue::Null));
}

#[test]
fn each_key_keeps_its_own_value() {
    let overrides = RuntimeOverrides::default();
    let budget: JsonValue = serde_json::from_str("25").unwrap();
    overrides.set("budget_rollover", JsonValue::Bool(true));
    overrides.set("max_ui_session_budget", budget.clone());
    assert_eq!(
        overrides.get("budget_rollover"),
        Some(JsonValue::Bool(true))
    );
    assert_eq!(overrides.get("max_ui_session_budget"), Some(budget));
}

#[test]
fn the_url_fields_are_stored_apart() {
    let overrides = RuntimeOverrides::default();
    let user: JsonValue = serde_json::from_str(r#"["user.example"]"#).unwrap();
    let provider: JsonValue = serde_json::from_str(r#"["provider.example"]"#).unwrap();
    overrides.set_user_url_allowed_hosts(user.clone());
    overrides.set_user_url_validation(false);
    overrides.set_provider_url_allowed_hosts(provider.clone());
    assert_eq!(overrides.user_url_allowed_hosts(), Some(user));
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(overrides.provider_url_allowed_hosts(), Some(provider));
}

#[test]
fn setting_only_validation_keeps_the_host_list() {
    let overrides = RuntimeOverrides::default();
    let hosts: JsonValue = serde_json::from_str(r#"["allowed.example"]"#).unwrap();
    overrides.set_user_url_allowed_hosts(hosts.clone());
    overrides.set_user_url_validation(true);
    assert_eq!(overrides.user_url_allowed_hosts(), Some(hosts));
    assert_eq!(overrides.user_url_validation(), Some(true));
}

#[test]
fn a_null_host_list_is_kept_as_given() {
    let overrides = RuntimeOverrides::default();
    overrides.set_user_url_allowed_hosts(JsonValue::Null);
    overrides.set_provider_url_allowed_hosts(JsonValue::Null);
    assert_eq!(overrides.user_url_allowed_hosts(), Some(JsonValue::Null));
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(JsonValue::Null)
    );
}
