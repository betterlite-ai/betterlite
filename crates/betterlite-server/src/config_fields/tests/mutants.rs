#![cfg(test)]

use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_config::sections::settings::JsonValue;
use serde_json::json;

use super::{
    ADMIN, PASSTHROUGH, VIEWER, bad_request, body_text, caller, delete, fixtures, listed_entry,
    object, state_with_general, update, value,
};
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::fields::ListDefault;
use crate::config_fields::litellm_fields::{
    UI_FIELDS, UiFieldType, UiLitellmField, validate_ui_value,
};
use crate::config_fields::models::{
    advertised_versions, allowed_clients, database_args, endpoints, header_mappings, spend_capture,
    stagger,
};
use crate::config_fields::plugin_keys::preserve_redacted_plugin_keys;
use crate::config_fields::ports::{ConfigFieldRuntime as _, ConfigFieldServices};
use crate::config_fields::read::{get_config_general_settings, list_config_general_settings};
use crate::config_fields::validation::{validate_alerting_args, validate_field};
use crate::config_fields::write::{delete_config_general_settings, update_config_general_settings};

fn ui_field(name: &str) -> UiLitellmField {
    UI_FIELDS
        .into_iter()
        .find(|field| field.name == name)
        .expect("a UI field")
}

fn accepted(field_name: &str, field_value: &JsonValue) {
    validate_field(field_name, field_value).expect("an accepted value");
}

fn refused(field_name: &str, field_value: &JsonValue) {
    drop(validate_field(field_name, field_value).expect_err("a refused value"));
}

#[tokio::test]
async fn a_bad_request_answers_400_with_the_detail_error_body() {
    let refusal = ConfigFieldError::BadRequest {
        detail: "Invalid field=x passed in.".to_owned(),
    };
    let response = refusal.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":{"error":"Invalid field=x passed in."}}"#
    );
}

#[test]
fn list_defaults_render_null_integer_and_float() {
    assert_eq!(ListDefault::Null.value(), JsonValue::Null);
    assert_eq!(ListDefault::Integer(30).value(), json!(30_i64));
    assert_eq!(ListDefault::Float(1.0_f64).value(), json!(1.0_f64));
}

#[test]
fn ui_field_type_names_are_the_dashboard_names() {
    assert_eq!(UiFieldType::Float.name(), "Float");
    assert_eq!(UiFieldType::Dollar.name(), "Dollar");
    assert_eq!(UiFieldType::Boolean.name(), "Boolean");
    assert_eq!(UiFieldType::Select.name(), "Select");
}

#[test]
fn a_cleared_ui_value_falls_back_to_its_default() {
    let ttl = ui_field("anthropic_prompt_caching_ttl");
    assert_eq!(
        validate_ui_value(ttl, &JsonValue::Null).expect("the null default"),
        JsonValue::Null
    );
    assert_eq!(
        validate_ui_value(ttl, &json!("")).expect("the empty default"),
        JsonValue::Null
    );
    let budget = ui_field("max_ui_session_budget");
    assert_eq!(
        validate_ui_value(budget, &json!("")).expect("the dollar default"),
        json!(1.0_f64)
    );
}

#[test]
fn a_select_ui_value_must_be_one_of_its_options() {
    let ttl = ui_field("anthropic_prompt_caching_ttl");
    assert_eq!(
        validate_ui_value(ttl, &json!("1h")).expect("a listed ttl"),
        json!("1h")
    );
    drop(validate_ui_value(ttl, &json!("2h")).expect_err("an unlisted ttl"));
    drop(validate_ui_value(ttl, &json!(2_i32)).expect_err("a number"));
}

#[test]
fn a_fraction_ui_value_stays_inside_its_open_unit_interval() {
    let fraction = ui_field("budget_exceeded_throttle_percentage");
    assert_eq!(
        validate_ui_value(fraction, &json!(0.5_f64)).expect("a fraction"),
        json!(0.5_f64)
    );
    drop(validate_ui_value(fraction, &json!(0.0_f64)).expect_err("zero"));
    drop(validate_ui_value(fraction, &json!(2.0_f64)).expect_err("above one"));
}

#[test]
fn a_dollar_ui_value_must_be_positive() {
    let budget = ui_field("max_ui_session_budget");
    assert_eq!(
        validate_ui_value(budget, &json!(0.5_f64)).expect("a dollar amount"),
        json!(0.5_f64)
    );
    drop(validate_ui_value(budget, &json!(0.0_f64)).expect_err("zero dollars"));
}

#[test]
fn endpoints_require_a_path_and_a_target() {
    assert!(endpoints(&value(
        r#"[{"path": "/bria", "target": "https://example.test"}]"#
    )));
    assert!(!endpoints(&value(
        r#"[{"target": "https://example.test"}]"#
    )));
    assert!(!endpoints(&value(r#"["/bria"]"#)));
}

#[test]
fn endpoints_check_a_nested_guardrail() {
    assert!(endpoints(&value(
        r#"[{"path": "/bria", "target": "https://example.test", "guardrails": {"g": null}}]"#
    )));
    assert!(endpoints(&value(
        r#"[{"path": "/bria", "target": "https://example.test", "guardrails": {"g": {"request_fields": ["messages"]}}}]"#
    )));
    assert!(!endpoints(&value(
        r#"[{"path": "/bria", "target": "https://example.test", "guardrails": {"g": true}}]"#
    )));
}

#[test]
fn header_mappings_forbid_an_unknown_key() {
    assert!(header_mappings(&value(
        r#"[{"header_name": "x-litellm-role", "litellm_user_role": "customer"}]"#
    )));
    assert!(!header_mappings(&value(
        r#"[{"header_name": "x-litellm-role", "litellm_user_role": "customer", "extra": true}]"#
    )));
    assert!(!header_mappings(&value(
        r#"[{"header_name": "x-litellm-role", "litellm_user_role": "admin"}]"#
    )));
    assert!(!header_mappings(&value(
        r#"[{"litellm_user_role": "customer"}]"#
    )));
}

#[test]
fn advertised_versions_are_the_legacy_revisions() {
    assert!(advertised_versions(&value(r#"["2024-11-05"]"#)));
    assert!(!advertised_versions(&value("[]")));
    assert!(!advertised_versions(&value(r#"["2020-01-01"]"#)));
    assert!(!advertised_versions(&value(r#""2024-11-05""#)));
}

#[test]
fn allowed_clients_require_an_alias_and_a_value() {
    assert!(allowed_clients(&value(
        r#"[{"alias": "claude", "value": "claude-desktop"}]"#
    )));
    assert!(!allowed_clients(&value(
        r#"[{"alias": "claude", "value": ""}]"#
    )));
    assert!(!allowed_clients(&value(r#"[{"alias": "claude"}]"#)));
}

#[test]
fn database_args_require_billing_mode_and_region() {
    assert!(database_args(&value(
        r#"{"billing_mode": "PAY_PER_REQUEST", "region_name": "us-east-1"}"#
    )));
    assert!(!database_args(&value(
        r#"{"billing_mode": "PAY_PER_REQUEST"}"#
    )));
    assert!(!database_args(&value(
        r#"{"billing_mode": "anything", "region_name": "us-east-1"}"#
    )));
}

#[test]
fn stagger_forbids_unknown_keys_and_negative_windows() {
    assert!(stagger(&value(r#"{"enabled": true, "window_seconds": 5}"#)));
    assert!(stagger(&value(r#"{"window_seconds": 0}"#)));
    assert!(!stagger(&value(r#"{"bogus": true}"#)));
    assert!(!stagger(&value(r#"{"window_seconds": -1}"#)));
}

#[test]
fn spend_capture_accepts_a_valid_settings_object() {
    assert!(spend_capture(&value(
        r#"{"threshold": 0.5, "lookback_days": 30, "providers": ["openai"]}"#
    )));
}

#[test]
fn spend_capture_refuses_a_threshold_outside_the_open_unit_interval() {
    assert!(!spend_capture(&value(r#"{"threshold": 0.0}"#)));
    assert!(!spend_capture(&value(r#"{"threshold": 2.0}"#)));
}

#[test]
fn spend_capture_refuses_a_lookback_outside_whole_days() {
    assert!(!spend_capture(&value(r#"{"lookback_days": 1.5}"#)));
    assert!(!spend_capture(&value(r#"{"lookback_days": 0}"#)));
}

#[test]
fn spend_capture_refuses_an_unknown_key_and_a_bad_provider() {
    assert!(!spend_capture(&value(r#"{"bogus": 1}"#)));
    assert!(!spend_capture(&value(r#"{"providers": ["azure"]}"#)));
    assert!(!spend_capture(&value(r#"{"providers": []}"#)));
}

#[test]
fn a_blank_stored_plugin_key_is_not_reused() {
    let incoming = value(r#"[{"name": "p", "plugin_key": "***"}]"#);
    let empty_key = value(r#"[{"name": "p", "plugin_key": ""}]"#);
    let empty_list = value(r#"[{"name": "p", "plugin_key": []}]"#);
    let zero_key = value(r#"[{"name": "p", "plugin_key": 0}]"#);
    let object_key = value(r#"[{"name": "p", "plugin_key": {"secret": true}}]"#);
    let empty_object_key = value(r#"[{"name": "p", "plugin_key": {}}]"#);
    assert_eq!(
        preserve_redacted_plugin_keys(&incoming, Some(&object_key))[0].get("plugin_key"),
        Some(&value(r#"{"secret": true}"#))
    );
    assert_eq!(
        preserve_redacted_plugin_keys(&incoming, Some(&empty_object_key))[0].get("plugin_key"),
        None
    );
    assert_eq!(
        preserve_redacted_plugin_keys(&incoming, Some(&empty_key))[0].get("plugin_key"),
        None
    );
    assert_eq!(
        preserve_redacted_plugin_keys(&incoming, Some(&empty_list))[0].get("plugin_key"),
        None
    );
    assert_eq!(
        preserve_redacted_plugin_keys(&incoming, Some(&zero_key))[0].get("plugin_key"),
        None
    );
}

#[test]
fn the_audit_identity_names_the_caller() {
    let identity = caller(ADMIN).audit_identity();
    assert_eq!(identity.user_id, Some("admin-user".to_owned()));
    assert!(identity.api_key.is_some());
}

#[test]
fn positive_integers_require_at_least_one() {
    accepted("max_in_flight_requests_per_worker", &json!(1_i32));
    refused("max_in_flight_requests_per_worker", &json!(0_i32));
    refused("max_in_flight_requests_per_worker", &json!(1.5_f64));
}

#[test]
fn non_negative_integers_accept_zero() {
    accepted("max_queued_requests_per_worker", &json!(0_i32));
    refused("max_queued_requests_per_worker", &json!(-1_i32));
}

#[test]
fn a_negative_integer_reports_the_int_type() {
    let refusal = validate_field("max_in_flight_requests_per_worker", &json!(-1_i32))
        .expect_err("a negative integer");
    assert_eq!(
        bad_request(refusal),
        "Invalid type of field value=<class 'int'> passed in."
    );
}

#[test]
fn at_least_one_integers_reject_zero() {
    accepted("max_failed_login_attempts_per_source", &json!(1_i32));
    refused("max_failed_login_attempts_per_source", &json!(0_i32));
}

#[test]
fn required_positive_integers_reject_zero_and_fractions() {
    accepted("proxy_config_reload_interval_seconds", &json!(1_i32));
    refused("proxy_config_reload_interval_seconds", &json!(0_i32));
    refused("proxy_config_reload_interval_seconds", &json!(1.5_f64));
}

#[test]
fn a_required_positive_timeout_rejects_zero() {
    accepted("admission_queue_timeout_seconds", &json!(1.0_f64));
    refused("admission_queue_timeout_seconds", &json!(0.0_f64));
}

#[test]
fn an_integer_dict_needs_integer_values() {
    accepted(
        "max_failed_login_attempts_per_source_overrides",
        &value(r#"{"10.0.0.1": 3}"#),
    );
    refused(
        "max_failed_login_attempts_per_source_overrides",
        &value(r#"{"10.0.0.1": "three"}"#),
    );
}

#[test]
fn a_string_list_needs_string_items() {
    accepted("allowed_file_extensions", &json!([".jsonl", ".pdf"]));
    refused("allowed_file_extensions", &json!([".jsonl", 3_i32]));
}

#[test]
fn a_supported_db_objects_list_only_names_known_objects() {
    accepted("supported_db_objects", &json!(["models", "tools"]));
    refused("supported_db_objects", &json!(["models", "bogus"]));
}

#[test]
fn database_type_is_dynamo_db() {
    accepted("database_type", &json!("dynamo_db"));
    refused("database_type", &json!("postgres"));
}

#[test]
fn alerting_minimums_reject_zero_and_accept_higher_values() {
    validate_alerting_args(&value(r#"{"spend_anomaly_baseline_days": 5}"#))
        .expect("above the minimum");
    validate_alerting_args(&value(r#"{"spend_anomaly_baseline_days": 1}"#))
        .expect("exactly the minimum");
    validate_alerting_args(&value(r#"{"user_spend_check_interval": 60}"#))
        .expect("exactly the minimum");
    drop(
        validate_alerting_args(&value(r#"{"spend_anomaly_baseline_days": 0}"#))
            .expect_err("below the minimum"),
    );
}

#[test]
fn alerting_booleans_accept_a_boolean_and_refuse_text() {
    validate_alerting_args(&value(r#"{"log_to_console": true}"#)).expect("a boolean");
    drop(validate_alerting_args(&value(r#"{"log_to_console": "yes"}"#)).expect_err("a string"));
}

#[test]
fn alerting_floats_refuse_text_as_a_valid_number() {
    let refusal = validate_alerting_args(&value(r#"{"spend_anomaly_multiplier": "fast"}"#))
        .expect_err("a string for a float");
    assert_eq!(
        bad_request(refusal),
        "Invalid alerting_args: spend_anomaly_multiplier: Input should be a valid number"
    );
}

#[test]
fn alerting_nulls_only_clear_a_nullable_float() {
    validate_alerting_args(&value(r#"{"daily_spend_per_user_threshold": null}"#))
        .expect("a cleared float");
    drop(
        validate_alerting_args(&value(r#"{"daily_report_frequency": null}"#))
            .expect_err("a null integer"),
    );
}

#[tokio::test]
async fn info_leaves_a_plugin_without_a_key_alone() {
    let fakes = fixtures();
    let mut state =
        state_with_general(r#"{"plugins": [{"name": "p", "url": "https://example.test"}]}"#);
    let info = get_config_general_settings(services!(fakes, state), &caller(ADMIN), "plugins")
        .await
        .expect("the plugin info");
    assert_eq!(info.field_value[0].get("plugin_key"), None);
}

#[tokio::test]
async fn list_prefers_the_resolved_value_over_the_stored_row() {
    let fakes = fixtures();
    fakes
        .rows
        .set("general_settings", value(r#"{"max_parallel_requests": 7}"#));
    let mut state = state_with_general("{}");
    state
        .general_settings
        .insert("max_parallel_requests", json!(5_i32))
        .expect("a runtime value");
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert_eq!(
        listed_entry(&listed, "max_parallel_requests").field_value,
        json!(5_i32)
    );
}

#[tokio::test]
async fn list_keeps_a_null_config_value_instead_of_the_stored_row() {
    let fakes = fixtures();
    fakes
        .rows
        .set("general_settings", value(r#"{"max_parallel_requests": 7}"#));
    let mut state = state_with_general(r#"{"max_parallel_requests": null}"#);
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert_eq!(
        listed_entry(&listed, "max_parallel_requests").field_value,
        JsonValue::Null
    );
}

#[tokio::test]
async fn list_answers_an_unset_pass_through_list_as_null() {
    let fakes = fixtures();
    fakes.rows.set(
        "general_settings",
        value(
            r#"{"pass_through_endpoints": [{"path": "/bria", "target": "https://example.test"}]}"#,
        ),
    );
    let mut state = state_with_general("{}");
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert_eq!(
        listed_entry(&listed, PASSTHROUGH).field_value,
        JsonValue::Null
    );
}

#[tokio::test]
async fn list_redacts_a_secret_resource_list_for_a_viewer_only() {
    let fakes = fixtures();
    let mut state = state_with_general("{}");
    state
        .general_settings
        .insert(
            PASSTHROUGH,
            value(r#"[{"path": "/bria", "target": "https://example.test"}]"#),
        )
        .expect("a runtime list");
    let admin = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the admin list");
    assert_eq!(
        listed_entry(&admin, PASSTHROUGH).field_value[0]["path"],
        json!("/bria")
    );
    let viewer = list_config_general_settings(services!(fakes, state), &caller(VIEWER))
        .await
        .expect("the viewer list");
    assert_eq!(
        listed_entry(&viewer, PASSTHROUGH).field_value,
        json!("REDACTED")
    );
}

#[tokio::test]
async fn list_marks_a_config_owned_field_read_only() {
    let fakes = fixtures();
    let mut state = state_with_general(r#"{"max_parallel_requests": 5}"#);
    state
        .general_settings
        .insert(
            PASSTHROUGH,
            value(r#"[{"path": "/bria", "target": "https://example.test"}]"#),
        )
        .expect("a runtime list");
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert!(!listed_entry(&listed, "max_parallel_requests").editable);
    assert!(listed_entry(&listed, PASSTHROUGH).editable);
}

#[tokio::test]
async fn list_marks_a_config_owned_ui_field_read_only() {
    let fakes = fixtures();
    let mut state = state_with_general("{}");
    state
        .litellm_settings
        .load_yaml(object(r#"{"budget_rollover": true}"#));
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert!(!listed_entry(&listed, "budget_rollover").editable);
    assert!(listed_entry(&listed, "max_ui_session_budget").editable);
}

#[tokio::test]
async fn list_marks_a_row_field_stored_in_db() {
    let fakes = fixtures();
    fakes
        .rows
        .set("general_settings", value(r#"{"store_model_in_db": true}"#));
    let mut state = state_with_general("{}");
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert_eq!(
        listed_entry(&listed, "store_model_in_db").stored_in_db,
        Some(true)
    );
}

#[tokio::test]
async fn ui_fields_report_their_default_and_stored_state() {
    let fakes = fixtures();
    let mut state = state_with_general("{}");
    fakes
        .runtime
        .set_ui_litellm_field(ui_field("budget_rollover"), json!(false));
    fakes
        .runtime
        .set_ui_litellm_field(ui_field("max_ui_session_budget"), json!(1.0_f64));
    fakes.runtime.set_ui_litellm_field(
        ui_field("budget_exceeded_throttle_percentage"),
        json!(2.0_f64),
    );
    let listed = list_config_general_settings(services!(fakes, state), &caller(ADMIN))
        .await
        .expect("the config list");
    assert_eq!(listed_entry(&listed, "budget_rollover").stored_in_db, None);
    assert_eq!(
        listed_entry(&listed, "max_ui_session_budget").stored_in_db,
        None
    );
    assert_eq!(
        listed_entry(&listed, "budget_exceeded_throttle_percentage").stored_in_db,
        Some(false)
    );
}

#[tokio::test]
async fn ui_persist_into_an_absent_section_saves_the_new_section() {
    let fakes = fixtures();
    let mut state = state_with_general("{}");
    update_config_general_settings(
        services!(fakes, state),
        &caller(ADMIN),
        &update("budget_rollover", json!(true)),
    )
    .await
    .expect("the UI persist");
    let writes = fakes.store.section_writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].changed.get("budget_rollover"), Some(&json!(true)));
}

#[tokio::test]
async fn ui_reset_without_a_section_leaves_the_snapshot_alone() {
    let fakes = fixtures();
    let mut state = state_with_general("{}");
    delete_config_general_settings(
        services!(fakes, state),
        &caller(ADMIN),
        &delete("budget_rollover"),
    )
    .await
    .expect("the UI reset");
    assert_eq!(state.snapshot().get("litellm_settings"), None);
}
