use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::settings_rules::JsonValue;
use tower::ServiceExt as _;

use crate::ui_settings_routes::get::get_response;
use crate::ui_settings_routes::ports::UiSettingsConfig as _;
use crate::ui_settings_routes::routes::routes;
use crate::ui_settings_routes::state::UiSettingsRoutesState;

use super::support::{FakePtu, Harness, PtuSetup, json, response_parts, settings, shared_config};

fn assert_sources(body: &JsonValue) {
    assert_eq!(body["source"]["enable_chat_ui"], json(r#""config""#));
    assert_eq!(
        body["source"]["disable_agents_for_internal_users"],
        json(r#""db""#)
    );
    assert_eq!(
        body["source"]["disable_custom_api_keys"],
        json(r#""default""#)
    );
    assert_eq!(
        body["source"]["enable_ptu_cost_attribution"],
        json(r#""default""#)
    );
    assert_eq!(
        body["source"]["apply_user_budget_to_team_keys"],
        json(r#""default""#)
    );
}

fn assert_field_schema(body: &JsonValue) {
    assert_eq!(
        body["field_schema"]["description"],
        json(r#""Configuration for UI-specific flags""#)
    );
    assert_eq!(
        body["field_schema"]["properties"]
            .as_object()
            .expect("the schema has properties")
            .len(),
        16
    );
}

#[tokio::test]
async fn get_hides_stored_extras_and_reports_db_config_and_default_sources() {
    let harness = Harness::new(
        Some(
            r#"{"enable_chat_ui": false, "disable_agents_for_internal_users": false, "extra_unknown": {"nested": [1]}}"#,
        ),
        r#"{"enable_chat_ui": true, "allow_agents_for_team_admins": true}"#,
        false,
    );
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 200);
    let values = &body["values"];
    assert_eq!(values["enable_chat_ui"], json("true"));
    assert_eq!(values["disable_agents_for_internal_users"], json("false"));
    assert_eq!(values["disable_custom_api_keys"], json("false"));
    assert_eq!(values["enabled_ui_pages_internal_users"], json("null"));
    assert_eq!(
        values.as_object().expect("the values are an object").len(),
        18
    );
    assert!(values.get("extra_unknown").is_none());
    assert_sources(&body);
    assert_field_schema(&body);
    let cached = harness.cache.calls();
    assert_eq!(cached.len(), 1);
    assert_eq!(
        cached[0].0,
        settings(r#"{"disable_agents_for_internal_users": false, "enable_chat_ui": false}"#)
    );
    assert_eq!(cached[0].1.to_bits(), 600.0_f64.to_bits());
}

#[tokio::test]
async fn get_applies_runtime_flags_to_general_settings() {
    let harness = Harness::new(
        Some(
            r#"{"disable_agents_for_internal_users": false, "team_admin_editable_team_fields": ["projects"]}"#,
        ),
        "{}",
        false,
    );
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["values"]["disable_agents_for_internal_users"],
        json("false")
    );
    let runtime = harness.config.general_settings();
    assert_eq!(
        runtime.get("disable_agents_for_internal_users"),
        Some(&json("false"))
    );
    assert_eq!(
        runtime.get("team_admin_editable_team_fields"),
        Some(&json(r#"["projects"]"#))
    );
}

#[tokio::test]
async fn get_reports_a_failed_row_read_as_an_internal_error() {
    let harness = Harness::new(None, "{}", false);
    harness.store.deny_reads();
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 500);
    assert_eq!(body["error"]["type"], json(r#""internal_server_error""#));
    assert!(harness.cache.calls().is_empty());
}

#[tokio::test]
async fn get_reports_a_native_transport_failure_as_database_unavailable() {
    let harness = Harness::new(None, "{}", false);
    harness.store.deny_transport();
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 503);
    assert_eq!(
        body,
        json(
            r#"{"error": {"message": "Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.", "type": "no_db_connection", "param": "None", "code": "503"}}"#
        )
    );
}

#[tokio::test]
async fn get_reports_a_configured_but_disabled_ptu_flag_as_config() {
    let harness = Harness::with_parts(
        None,
        shared_config("{}", false),
        PtuSetup::ConfiguredDisabled,
    );
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 200);
    assert_eq!(body["values"]["enable_ptu_cost_attribution"], json("false"));
    assert_eq!(
        body["source"]["enable_ptu_cost_attribution"],
        json(r#""config""#)
    );
}

#[tokio::test]
async fn get_reports_a_configured_derived_ptu_flag() {
    let harness = Harness::new(None, "{}", false);
    let state = UiSettingsRoutesState {
        ptu: Arc::new(FakePtu::new(PtuSetup::ConfiguredEnabled)),
        ..harness.state.clone()
    };
    let (status, body) = response_parts(get_response(&state).await).await;
    assert_eq!(status, 200);
    assert_eq!(body["values"]["enable_ptu_cost_attribution"], json("true"));
    assert_eq!(
        body["source"]["enable_ptu_cost_attribution"],
        json(r#""config""#)
    );
}

#[tokio::test]
async fn get_refreshes_the_cache_before_an_invalid_stored_value_fails() {
    let harness = Harness::new(Some(r#"{"enable_chat_ui": "maybe"}"#), "{}", false);
    let (status, body) = response_parts(get_response(&harness.state).await).await;
    assert_eq!(status, 500);
    assert_eq!(body["error"]["type"], json(r#""internal_server_error""#));
    assert_eq!(body["error"]["message"], json(r#""Internal server error""#));
    assert_eq!(harness.cache.calls().len(), 1);
}

#[tokio::test]
async fn get_without_a_database_answers_the_detail_envelope() {
    let harness = Harness::new(None, "{}", false);
    let state = UiSettingsRoutesState {
        store: None,
        ..harness.state.clone()
    };
    let (status, body) = response_parts(get_response(&state).await).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        json(r#"{"detail": {"error": "Database not connected. Please connect a database."}}"#)
    );
}

#[tokio::test]
async fn get_is_public_and_served_by_the_router() {
    let harness = Harness::new(None, "{}", false);
    let application = routes(harness.state.clone()).public;
    let response = application
        .oneshot(
            Request::builder()
                .uri("/get/ui_settings")
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the body reads");
    let body: JsonValue = serde_json::from_slice(&bytes).expect("the body is JSON");
    assert_eq!(body["values"]["enable_chat_ui"], json("false"));
    assert_eq!(
        body["field_schema"]["description"],
        json(r#""Configuration for UI-specific flags""#)
    );
}
