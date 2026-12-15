#![cfg(test)]

use std::error::Error as _;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::provider_url_destination::pattern::{AllowedDestination, Scheme};
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::RuntimeOverrides;

fn parse(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn parse_flag(value: &JsonValue) -> Result<bool, String> {
    value.as_bool().ok_or_else(|| "not a boolean".to_owned())
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8(bytes).expect("log output is UTF-8")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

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
    let value = parse(text);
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
    assert!(overrides.url_policy().is_none());
    assert!(overrides.provider_url_policy().is_none());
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
    let budget = parse("25");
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
    overrides
        .set_user_url_allowed_hosts(parse(r#"["user.example"]"#))
        .unwrap();
    overrides.set_user_url_validation(false);
    overrides
        .set_provider_url_allowed_hosts(parse(r#"["provider.example"]"#))
        .unwrap();
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["user.example".to_owned()])
    );
    assert_eq!(overrides.user_url_validation(), Some(false));
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![AllowedDestination {
            host: "provider.example".to_owned(),
            scheme: None,
            port: None,
        }])
    );
}

#[test]
fn setting_only_validation_keeps_the_host_list() {
    let overrides = RuntimeOverrides::default();
    overrides
        .set_user_url_allowed_hosts(parse(r#"["allowed.example"]"#))
        .unwrap();
    overrides.set_user_url_validation(true);
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["allowed.example".to_owned()])
    );
    assert_eq!(overrides.user_url_validation(), Some(true));
    let policy = overrides.url_policy().unwrap();
    assert!(policy.user_url_validation);
    assert_eq!(
        policy.user_url_allowed_hosts,
        vec!["allowed.example".to_owned()]
    );
}

#[test]
fn setting_only_hosts_keeps_the_validation_flag() {
    let overrides = RuntimeOverrides::default();
    overrides.set_user_url_validation(false);
    overrides
        .set_user_url_allowed_hosts(parse(r#"["allowed.example"]"#))
        .unwrap();
    let policy = overrides.url_policy().unwrap();
    assert!(!policy.user_url_validation);
    assert_eq!(
        policy.user_url_allowed_hosts,
        vec!["allowed.example".to_owned()]
    );
}

#[test]
fn validation_alone_sets_a_policy_with_the_default_hosts() {
    let overrides = RuntimeOverrides::default();
    overrides.set_user_url_validation(true);
    let policy = overrides.url_policy().unwrap();
    assert!(policy.user_url_validation);
    assert!(policy.user_url_allowed_hosts.is_empty());
}

#[test]
fn a_null_host_list_is_an_empty_list() {
    let overrides = RuntimeOverrides::default();
    overrides
        .set_user_url_allowed_hosts(JsonValue::Null)
        .unwrap();
    overrides
        .set_provider_url_allowed_hosts(JsonValue::Null)
        .unwrap();
    assert_eq!(overrides.user_url_allowed_hosts(), Some(Vec::new()));
    assert_eq!(overrides.user_url_validation(), None);
    assert_eq!(overrides.provider_url_allowed_hosts(), Some(Vec::new()));
    let policy = overrides.url_policy().unwrap();
    assert!(policy.user_url_validation);
    assert!(policy.user_url_allowed_hosts.is_empty());
    let provider = overrides.provider_url_policy().unwrap();
    assert!(provider.allowed_hosts.is_empty());
}

#[rstest]
#[case::not_a_list(r#""allowed.example""#)]
#[case::number("4")]
#[case::mixed_list(r#"["allowed.example", 4]"#)]
#[case::null_entry("[null]")]
#[case::secret_value(r#"["https://allowed.example?token=sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 4]"#)]
fn an_invalid_user_host_list_is_rejected_and_keeps_the_stored_one(#[case] raw: &str) {
    let overrides = RuntimeOverrides::default();
    overrides
        .set_user_url_allowed_hosts(parse(r#"["allowed.example"]"#))
        .unwrap();
    overrides.set_user_url_validation(false);
    let error = overrides
        .set_user_url_allowed_hosts(parse(raw))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the user_url_allowed_hosts setting must be a list of host strings"
    );
    assert!(!error.to_string().contains("sk-aaaaaaaa"));
    assert_eq!(
        overrides.user_url_allowed_hosts(),
        Some(vec!["allowed.example".to_owned()])
    );
    let policy = overrides.url_policy().unwrap();
    assert!(!policy.user_url_validation);
    assert_eq!(
        policy.user_url_allowed_hosts,
        vec!["allowed.example".to_owned()]
    );
}

#[test]
fn a_token_bearing_string_in_place_of_the_host_list_is_redacted_in_debug() {
    let overrides = RuntimeOverrides::default();
    let leaked = "https://allowed.example?token=sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let error = overrides
        .set_user_url_allowed_hosts(JsonValue::String(leaked.to_owned()))
        .unwrap_err();
    let debug = format!("{error:?}");
    assert!(debug.contains("user_url_allowed_hosts"));
    assert!(!debug.contains("sk-aaaaaaaa"));
    assert!(!debug.contains("allowed.example"));
    assert!(error.source().is_some());
}

#[test]
fn an_invalid_host_list_does_not_set_a_policy_on_a_new_store() {
    let overrides = RuntimeOverrides::default();
    let user_error = overrides
        .set_user_url_allowed_hosts(parse(r#""allowed.example""#))
        .unwrap_err();
    assert_eq!(
        user_error.to_string(),
        "the user_url_allowed_hosts setting must be a list of host strings"
    );
    assert!(overrides.url_policy().is_none());
    assert_eq!(overrides.user_url_allowed_hosts(), None);
}

#[test]
fn an_invalid_provider_host_list_is_rejected_and_keeps_the_stored_one() {
    let overrides = RuntimeOverrides::default();
    overrides
        .set_provider_url_allowed_hosts(parse(r#"["provider.example"]"#))
        .unwrap();
    let error = overrides
        .set_provider_url_allowed_hosts(parse(r#"{"hosts": ["evil.example"]}"#))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the provider_url_allowed_hosts setting must be a list of host strings"
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![AllowedDestination {
            host: "provider.example".to_owned(),
            scheme: None,
            port: None,
        }])
    );
    let numeric = overrides
        .set_provider_url_allowed_hosts(parse(r#"["provider.example", 9]"#))
        .unwrap_err();
    assert_eq!(
        numeric.to_string(),
        "the provider_url_allowed_hosts setting must be a list of host strings"
    );
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(vec![AllowedDestination {
            host: "provider.example".to_owned(),
            scheme: None,
            port: None,
        }])
    );
}

#[test]
fn provider_entries_that_do_not_parse_are_dropped() {
    let overrides = RuntimeOverrides::default();
    assert!(overrides.provider_url_policy().is_none());
    overrides
        .set_provider_url_allowed_hosts(parse(
            r#"["API.Example.COM.", "ftp://bad.example", "https://api.example.com/v1", "user@evil.example"]"#,
        ))
        .unwrap();
    let expected = vec![
        AllowedDestination {
            host: "api.example.com".to_owned(),
            scheme: None,
            port: None,
        },
        AllowedDestination {
            host: "api.example.com".to_owned(),
            scheme: Some(Scheme::Https),
            port: Some(443),
        },
    ];
    assert_eq!(
        overrides.provider_url_allowed_hosts(),
        Some(expected.clone())
    );
    let policy = overrides.provider_url_policy().unwrap();
    assert_eq!(policy.allowed_hosts, expected);
}

#[test]
fn current_stored_value_wins() {
    let overrides = RuntimeOverrides::default();
    overrides.set("budget_rollover", JsonValue::Bool(true));
    assert!(overrides.current("budget_rollover", &false, parse_flag));
    overrides.set("budget_rollover", JsonValue::Bool(false));
    assert!(!overrides.current("budget_rollover", &true, parse_flag));
}

#[test]
fn current_without_stored_value_uses_startup() {
    let overrides = RuntimeOverrides::default();
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    assert!(!overrides.current("budget_rollover", &false, parse_flag));
}

#[test]
fn current_refused_value_uses_startup_and_warns_once() {
    let (logs, _guard) = capture_logs();
    let overrides = RuntimeOverrides::default();
    overrides.set("budget_rollover", parse(r#""not-a-flag""#));
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    let text = logs.text();
    assert_eq!(text.matches("budget_rollover").count(), 1);
    assert!(text.contains("WARN"));
}

#[test]
fn current_another_refused_value_warns_again() {
    let (logs, _guard) = capture_logs();
    let overrides = RuntimeOverrides::default();
    overrides.set("budget_rollover", parse(r#""not-a-flag""#));
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    overrides.set("budget_rollover", parse("7"));
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    assert_eq!(logs.text().matches("budget_rollover").count(), 2);
}

#[test]
fn current_other_keys_warn_separately() {
    let (logs, _guard) = capture_logs();
    let overrides = RuntimeOverrides::default();
    let refused = parse(r#""not-a-flag""#);
    overrides.set("budget_rollover", refused.clone());
    overrides.set("mcp_tool_search", refused);
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    assert!(overrides.current("mcp_tool_search", &true, parse_flag));
    let text = logs.text();
    assert_eq!(text.matches("budget_rollover").count(), 1);
    assert_eq!(text.matches("mcp_tool_search").count(), 1);
}

#[test]
fn current_successful_read_after_refusal_returns_stored() {
    let overrides = RuntimeOverrides::default();
    overrides.set("budget_rollover", parse(r#""not-a-flag""#));
    assert!(overrides.current("budget_rollover", &true, parse_flag));
    overrides.set("budget_rollover", JsonValue::Bool(false));
    assert!(!overrides.current("budget_rollover", &true, parse_flag));
}
