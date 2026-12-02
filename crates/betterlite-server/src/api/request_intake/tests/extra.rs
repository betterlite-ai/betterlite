use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::*;

#[tokio::test]
async fn query_unavailable_is_empty() {
    let fixture = fixture("http://127.0.0.1:9/v1", "");
    let mut request = facts_with(&[], None, None);
    request.query = vec![(String::from("api-version"), String::from("2024-06-01"))];
    request.query_unavailable = true;
    let result = run_core(&fixture, json(CHAT), request, "{}");
    assert!(!result.data.contains_key("api_version"));
}

pub(super) fn budget_body() -> Json {
    json(
        r#"{"model":"g","messages":[],"tags":["request","same"],"metadata":{"tags":["request","same"],"spend_logs_metadata":{"request":"wins"}}}"#,
    )
}

pub(super) fn assert_provenance(slot: &IndexMap<String, Json>) {
    assert_eq!(
        text_list(slot, "inherited_tags"),
        vec![
            String::from("key"),
            String::from("same"),
            String::from("team"),
            String::from("project")
        ]
    );
    assert_eq!(
        text_list(slot, "caller_tags"),
        vec![String::from("request"), String::from("same")]
    );
    let spend_logs = object_field(slot, "spend_logs_metadata");
    assert_eq!(text(spend_logs, "request"), Some("wins"));
    assert_eq!(text(spend_logs, "team"), Some("adds"));
    assert_eq!(text(spend_logs, "key"), Some("adds"));
    assert_eq!(
        text(slot, "otel_service_name_override"),
        Some("key-override")
    );
    assert_eq!(text(slot, "otel_service_name"), Some("key"));
}

pub(super) fn assert_budget_fields(result: &RequestIntakeResult) {
    let slot = slot_of(result);
    assert_eq!(number(slot, "user_api_key_spend"), Some(1.5));
    assert_eq!(number(slot, "user_api_key_max_budget"), Some(10.0));
    assert_eq!(number(slot, "user_api_key_team_spend"), Some(2.5));
    assert_eq!(number(slot, "user_api_key_team_max_budget"), Some(20.0));
    assert_eq!(number(slot, "user_api_key_user_spend"), Some(3.5));
    assert_eq!(number(slot, "user_api_key_user_max_budget"), Some(30.0));
    assert_eq!(
        number(slot, "user_api_key_end_user_model_max_budget"),
        Some(40.0)
    );
    assert_eq!(
        slot.get("user_api_key_model_max_budget"),
        Some(&json(r#"{"g":5}"#))
    );
    assert_eq!(
        slot.get("user_api_key_team_model_max_budget"),
        Some(&json(r#"{"g":6}"#))
    );
    assert_eq!(
        slot.get("user_api_key_user_model_max_budget"),
        Some(&json(r#"{"g":7}"#))
    );
    assert_eq!(
        text(slot, "user_api_key_request_route"),
        Some("/v1/chat/completions")
    );
    assert_eq!(
        text(slot, "user_api_key_object_permission_id"),
        Some("obj-1")
    );
    assert_eq!(
        text(slot, "user_api_key_team_object_permission_id"),
        Some("team-obj-1")
    );
    let key_metadata = object_field(slot, "user_api_key_metadata");
    assert_eq!(text(key_metadata, "otel_service_name"), Some("key"));
    let team_metadata = object_field(slot, "user_api_key_team_metadata");
    assert_eq!(text(team_metadata, "otel_service_name"), Some("team"));
    assert_eq!(text(&result.data, "allowed_model_region"), Some("eu"));
    assert_eq!(
        text(slot, "endpoint"),
        Some("http://proxy.local/v1/chat/completions")
    );
    assert!(
        slot.get("headers").is_some(),
        "the safe headers are present"
    );
    assert_eq!(slot.get("litellm_received_at"), Some(&Json::Null));
    assert_eq!(slot.get("litellm_parent_otel_span"), Some(&Json::Null));
    assert_eq!(
        slot.get("llm_api_timing_windows"),
        Some(&Json::List(Vec::new()))
    );
}

#[tokio::test]
async fn identity_defaults_and_forwarded_for() {
    let plain = fixture("http://127.0.0.1:9/v1", "");
    let empty = run_core(&plain, json(CHAT), facts_with(&[], None, None), "{}");
    assert_eq!(text(slot_of(&empty), "user_agent"), Some(""));
    assert_eq!(text(slot_of(&empty), "requester_ip_address"), Some(""));
    let forwarded = fixture(
        "http://127.0.0.1:9/v1",
        "general_settings:\n  use_x_forwarded_for: true\n",
    );
    let chosen = run_core(
        &forwarded,
        json(CHAT),
        facts_with(
            &[
                ("x-forwarded-for", "198.51.100.7"),
                ("user-agent", "Mozilla/5.0"),
            ],
            Some("203.0.113.9"),
            None,
        ),
        "{}",
    );
    assert_eq!(
        text(slot_of(&chosen), "requester_ip_address"),
        Some("198.51.100.7")
    );
    assert_eq!(text(slot_of(&chosen), "user_agent"), Some("Mozilla/5.0"));
    let fallback = run_core(
        &forwarded,
        json(CHAT),
        facts_with(&[], Some("203.0.113.9"), None),
        "{}",
    );
    assert_eq!(
        text(slot_of(&fallback), "requester_ip_address"),
        Some("203.0.113.9")
    );
    let plain_peer = run_core(
        &plain,
        json(CHAT),
        facts_with(
            &[("x-forwarded-for", "198.51.100.7")],
            Some("203.0.113.9"),
            None,
        ),
        "{}",
    );
    assert_eq!(
        text(slot_of(&plain_peer), "requester_ip_address"),
        Some("203.0.113.9")
    );
}
