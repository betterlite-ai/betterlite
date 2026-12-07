#![cfg_attr(
    test,
    expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the fixtures write LiteLLM JSON with json! and compare serde_json values"
    )
)]

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::auth_context::AuthContext;
use rstest::rstest;
use serde_json::json;

use super::super::error::{DATABASE_NOT_CONNECTED, STORAGE_DISABLED};
use super::super::state::ConfigOverlayPortError;
use super::super::{GET_SSO_SETTINGS_PATH, UPDATE_SSO_SETTINGS_PATH};
use super::fakes::{
    Failure, FakeEnvironmentVariables, FakeOverlay, FakeSso, Harness, StoreDisabled, at, cipher,
    json_text, keyed_principal, principal, sealed, send, update, written_settings,
};
use crate::env_value_codec::decrypt_env;

#[tokio::test]
async fn get_masks_secrets_and_reports_env_and_default_provenance() {
    let harness = Harness::new();
    let secrets = cipher();
    harness.set_sso_row(&json!({
        "google_client_id": "db-id",
        "google_client_secret": sealed(&secrets, "abcd"),
        "generic_client_secret": sealed(&secrets, "abcdefghijkl"),
    }));
    harness.boot("GENERIC_CLIENT_ID", "env-id");
    harness.boot("GENERIC_SCOPE", "");

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(at(&body, "/values/google_client_secret"), json!("****"));
    assert_eq!(
        at(&body, "/values/generic_client_secret"),
        json!("abcd****ijkl")
    );
    assert_eq!(at(&body, "/provenance/google_client_id"), json!("db"));
    assert_eq!(at(&body, "/provenance/generic_client_id"), json!("env"));
    assert_eq!(at(&body, "/provenance/generic_scope"), json!("default"));
    assert_eq!(
        at(&body, "/provenance/saml_idp_metadata_url"),
        json!("unset")
    );
}

#[tokio::test]
async fn get_resolves_each_value_from_the_row_env_or_default() {
    let harness = Harness::new();
    harness.set_sso_row(&json!({"google_client_id": "db-id"}));
    harness.boot("GENERIC_CLIENT_ID", "env-id");
    harness.boot("GENERIC_SCOPE", "");

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(at(&body, "/values/google_client_id"), json!("db-id"));
    assert_eq!(at(&body, "/values/generic_client_id"), json!("env-id"));
    assert_eq!(
        at(&body, "/values/generic_scope"),
        json!("openid email profile")
    );
    assert_eq!(at(&body, "/values/saml_idp_metadata_url"), JsonValue::Null);
}

#[tokio::test]
async fn get_returns_the_sso_field_schema() {
    let harness = Harness::new();

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        at(&body, "/field_schema/description"),
        json!("Configuration for SSO environment variables and settings")
    );
    assert_eq!(
        at(&body, "/field_schema/properties/generic_scope/type"),
        json!("string")
    );
    assert_eq!(
        at(&body, "/field_schema/properties/role_mappings/type"),
        json!("string")
    );
    assert_eq!(
        at(&body, "/field_schema/properties/proxy_base_url/description"),
        json!("Base URL of the proxy server for SSO redirects")
    );
}

#[tokio::test]
async fn get_publishes_nothing_and_keeps_the_boot_values() {
    let harness = Harness::new();
    harness.boot("GENERIC_CLIENT_ID", "env-id");

    let (status, _body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(harness.written().is_empty());
    assert!(harness.audit_records().is_empty());
    assert_eq!(
        harness.environment_values().get("GENERIC_CLIENT_ID"),
        Some(&String::from("env-id"))
    );
    assert_eq!(harness.overlay_calls(), 0);
}

#[tokio::test]
async fn get_refuses_a_legacy_text_row_instead_of_parsing_it() {
    let harness = Harness::new();
    harness.set_sso_row(&JsonValue::String(
        json!({"google_client_id": "legacy-id"}).to_string(),
    ));

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/error/message"), json!("Internal server error"));
    assert_eq!(at(&body, "/error/type"), json!("internal_server_error"));
}

#[tokio::test]
async fn get_requires_a_database() {
    let mut harness = Harness::new();
    harness.state.database = None;

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/detail/error"), json!(DATABASE_NOT_CONNECTED));
}

#[tokio::test]
async fn get_answers_a_transport_failure_as_503() {
    let harness = Harness::with_sso(FakeSso::failing_read(Failure::Unavailable));

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(at(&body, "/error/type"), json!("no_db_connection"));
    assert_eq!(at(&body, "/error/param"), json!("None"));
    assert_eq!(at(&body, "/error/code"), json!("503"));
}

#[tokio::test]
async fn get_answers_a_database_record_error_as_the_internal_error() {
    let harness = Harness::with_sso(FakeSso::failing_read(Failure::DatabaseRecord));

    let (status, body) = send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        json!({
            "error": {
                "message": "Internal server error",
                "type": "internal_server_error",
            },
        })
    );
}

#[tokio::test]
async fn update_echoes_secrets_and_stores_them_encrypted() {
    let harness = Harness::new();

    let (status, body) = update(
        &harness,
        json!({
            "google_client_id": "new-id",
            "google_client_secret": "super-secret-value",
            "microsoft_tenant": "tenant-1",
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        at(&body, "/message"),
        json!("SSO settings updated successfully")
    );
    assert_eq!(at(&body, "/status"), json!("success"));
    assert_eq!(
        at(&body, "/settings/google_client_secret"),
        json!("super-secret-value")
    );
    assert_eq!(at(&body, "/settings/google_client_id"), json!("new-id"));
    let written = written_settings(&harness);
    let stored_secret = written.get("google_client_secret").unwrap();
    assert!(
        stored_secret
            .as_str()
            .is_some_and(|text| text != "super-secret-value")
    );
    let decrypted = decrypt_env(&written, &cipher());
    assert_eq!(
        decrypted.get("google_client_secret"),
        Some(&json!("super-secret-value"))
    );
    assert_eq!(decrypted.get("google_client_id"), Some(&json!("new-id")));
    assert_eq!(decrypted.get("generic_scope"), Some(&JsonValue::Null));
}

#[tokio::test]
async fn update_publishes_the_mapped_values_and_reloads_once() {
    let harness = Harness::new();

    let (status, _body) = update(
        &harness,
        json!({
            "google_client_id": "new-id",
            "google_client_secret": "super-secret-value",
            "microsoft_tenant": "tenant-1",
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let values = harness.environment_values();
    assert_eq!(
        values.get("GOOGLE_CLIENT_ID"),
        Some(&String::from("new-id"))
    );
    assert_eq!(
        values.get("GOOGLE_CLIENT_SECRET"),
        Some(&String::from("super-secret-value"))
    );
    assert_eq!(
        values.get("MICROSOFT_TENANT"),
        Some(&String::from("tenant-1"))
    );
    assert!(!values.contains_key("GENERIC_SCOPE"));
    assert_eq!(harness.overlay_calls(), 1);
}

#[tokio::test]
async fn update_replaces_the_whole_record_and_clears_omitted_fields() {
    let harness = Harness::new();
    harness.set_sso_row(&json!({
        "google_client_id": "old-id",
        "microsoft_tenant": "old-tenant",
    }));

    let (status, body) = update(&harness, json!({"microsoft_tenant": "new-tenant"})).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(at(&body, "/settings/google_client_id"), JsonValue::Null);
    assert_eq!(
        body.pointer("/settings")
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        20
    );
    let decrypted = decrypt_env(&written_settings(&harness), &cipher());
    assert_eq!(decrypted.get("google_client_id"), Some(&JsonValue::Null));
    assert_eq!(
        decrypted.get("microsoft_tenant"),
        Some(&json!("new-tenant"))
    );
    let values = harness.environment_values();
    assert!(!values.contains_key("GOOGLE_CLIENT_ID"));
    assert_eq!(
        values.get("MICROSOFT_TENANT"),
        Some(&String::from("new-tenant"))
    );
    let records = harness.audit_records();
    let before = json_text(records[0].before.as_ref().unwrap());
    assert_eq!(at(&before, "/google_client_id"), json!("old-id"));
    assert_eq!(at(&before, "/microsoft_tenant"), json!("old-tenant"));
}

#[tokio::test]
async fn update_removes_an_environment_value_for_an_empty_string_field() {
    let harness = Harness::new();
    harness.boot("GOOGLE_CLIENT_ID", "env-id");

    let (status, _body) = update(&harness, json!({"google_client_id": ""})).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        !harness
            .environment_values()
            .contains_key("GOOGLE_CLIENT_ID")
    );
}

#[tokio::test]
async fn update_reads_a_legacy_text_row_as_its_before_image() {
    let harness = Harness::new();
    harness.set_sso_row(&JsonValue::String(
        json!({"google_client_id": "old-id"}).to_string(),
    ));

    let (status, _body) = update(&harness, json!({"google_client_id": "new-id"})).await;

    assert_eq!(status, StatusCode::OK);
    let records = harness.audit_records();
    let before = json_text(records[0].before.as_ref().unwrap());
    assert_eq!(at(&before, "/google_client_id"), json!("old-id"));
}

#[tokio::test]
async fn update_skips_the_before_image_for_a_falsey_row() {
    let harness = Harness::new();
    harness.set_sso_row(&json!({}));

    let (status, _body) = update(&harness, json!({"google_client_id": "new-id"})).await;

    assert_eq!(status, StatusCode::OK);
    let records = harness.audit_records();
    assert_eq!(records[0].before, None);
}

async fn update_structured_mappings(harness: &Harness) -> (StatusCode, JsonValue) {
    update(
        harness,
        json!({
            "role_mappings": {
                "provider": "generic",
                "group_claim": "groups",
                "default_role": "internal_user",
                "roles": {"proxy_admin": ["admins"]},
            },
            "team_mappings": {"team_ids_jwt_field": "groups.teams"},
        }),
    )
    .await
}

#[tokio::test]
async fn update_keeps_role_and_team_mappings_structured() {
    let harness = Harness::new();
    let (status, body) = update_structured_mappings(&harness).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        at(&body, "/settings/role_mappings/provider"),
        json!("generic")
    );
    assert_eq!(
        at(&body, "/settings/role_mappings/default_role"),
        json!("internal_user")
    );
    assert_eq!(
        at(&body, "/settings/role_mappings/roles/proxy_admin/0"),
        json!("admins")
    );
    assert_eq!(
        at(&body, "/settings/team_mappings/team_ids_jwt_field"),
        json!("groups.teams")
    );
    let written = written_settings(&harness);
    assert!(
        written
            .get("role_mappings")
            .is_some_and(JsonValue::is_object)
    );
    assert!(
        written
            .get("team_mappings")
            .is_some_and(JsonValue::is_object)
    );
}

#[tokio::test]
async fn update_stores_structured_mappings_unencrypted_and_unpublished() {
    let harness = Harness::new();
    let (status, body) = update_structured_mappings(&harness).await;

    assert_eq!(status, StatusCode::OK);
    let written = written_settings(&harness);
    // non-string mappings are neither encrypted nor published as environment values
    assert_eq!(
        written.get("role_mappings"),
        body.pointer("/settings/role_mappings")
    );
    assert!(!harness.environment_values().contains_key("ROLE_MAPPINGS"));
    assert!(harness.updated_rows().is_empty());
}

#[tokio::test]
async fn update_removes_only_the_sso_environment_variables_from_the_config_row() {
    let harness = Harness::new();
    harness.set_environment_variables(json!({
        "GOOGLE_CLIENT_ID": "old",
        "GENERIC_CLIENT_SECRET": "old-secret",
        "DATABASE_URL": "postgres://db",
        "CUSTOM_FLAG": "keep",
    }));

    let (status, _body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::OK);
    let rows = harness.updated_rows();
    assert_eq!(rows.len(), 1);
    let entries = &rows[0];
    assert!(!entries.contains_key("GOOGLE_CLIENT_ID"));
    assert!(!entries.contains_key("GENERIC_CLIENT_SECRET"));
    assert_eq!(
        entries.get("DATABASE_URL"),
        Some(&JsonData::String(String::from("postgres://db")))
    );
    assert_eq!(
        entries.get("CUSTOM_FLAG"),
        Some(&JsonData::String(String::from("keep")))
    );
    assert_eq!(
        harness.invalidations(),
        vec![String::from("environment_variables")]
    );
}

#[tokio::test]
async fn update_parses_a_legacy_string_environment_variables_row() {
    let harness = Harness::new();
    harness.set_environment_variables(JsonValue::String(
        json!({"GOOGLE_CLIENT_ID": "old", "CUSTOM_FLAG": "keep"}).to_string(),
    ));

    let (status, _body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::OK);
    let rows = harness.updated_rows();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].contains_key("GOOGLE_CLIENT_ID"));
    assert_eq!(
        rows[0].get("CUSTOM_FLAG"),
        Some(&JsonData::String(String::from("keep")))
    );
}

#[rstest]
#[case::array("[1]")]
#[case::null("null")]
#[tokio::test]
async fn update_refuses_a_legacy_string_environment_variables_row_that_is_not_an_object(
    #[case] row: &str,
) {
    let harness = Harness::new();
    harness.set_environment_variables(JsonValue::String(row.to_owned()));

    let (status, body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        at(&body, "/detail/error"),
        json!(
            "Error updating environment_variables: the environment_variables row is not a JSON object"
        )
    );
    assert_eq!(harness.written().len(), 1);
    assert!(harness.updated_rows().is_empty());
    assert!(harness.invalidations().is_empty());
}

#[rstest]
#[case::boolean("true")]
#[case::number("1")]
#[case::array("[1]")]
#[tokio::test]
async fn update_refuses_a_non_object_environment_variables_row(#[case] row: &str) {
    let harness = Harness::new();
    harness.set_environment_variables(serde_json::from_str::<JsonValue>(row).unwrap());

    let (status, body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        at(&body, "/detail/error"),
        json!(
            "Error updating environment_variables: the environment_variables row is not a JSON object"
        )
    );
    assert!(harness.updated_rows().is_empty());
    assert!(harness.invalidations().is_empty());
}

#[tokio::test]
async fn update_treats_a_null_environment_variables_row_as_empty() {
    let harness = Harness::new();
    harness.set_environment_variables(JsonValue::Null);

    let (status, _body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::OK);
    let rows = harness.updated_rows();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].is_empty());
    assert_eq!(
        harness.invalidations(),
        vec![String::from("environment_variables")]
    );
}

#[tokio::test]
async fn update_skips_the_cleanup_for_an_absent_environment_variables_row() {
    let harness = Harness::new();

    let (status, _body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::OK);
    assert!(harness.updated_rows().is_empty());
    assert!(harness.invalidations().is_empty());
}

#[tokio::test]
async fn update_answers_a_legacy_string_environment_variables_row_that_is_not_json() {
    let harness = Harness::new();
    harness.set_environment_variables(JsonValue::String(String::from("not json")));

    let (status, body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        at(&body, "/detail/error"),
        json!(
            "Error updating environment_variables: the environment_variables row is not valid JSON"
        )
    );
    assert!(harness.updated_rows().is_empty());
    assert!(harness.invalidations().is_empty());
}

#[tokio::test]
async fn update_answers_the_cleanup_failure_after_its_other_changes_land() {
    let harness = Harness::with_environment_variables(
        FakeEnvironmentVariables::failing_invalidation("redis down"),
    );
    harness.set_environment_variables(json!({"GOOGLE_CLIENT_ID": "old"}));

    let (status, body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        at(&body, "/detail/error"),
        json!(
            "Error updating environment_variables: the config parameter cache could not be invalidated: redis down"
        )
    );
    assert_eq!(harness.written().len(), 1);
    assert_eq!(
        harness.environment_values().get("GOOGLE_CLIENT_ID"),
        Some(&String::from("new"))
    );
    assert_eq!(harness.audit_records().len(), 1);
    assert_eq!(harness.updated_rows().len(), 1);
}

#[tokio::test]
async fn update_answers_a_cleanup_write_failure_after_the_sso_row_changed() {
    let harness = Harness::with_environment_variables(FakeEnvironmentVariables::failing_update(
        Failure::Other,
    ));
    harness.set_environment_variables(json!({"GOOGLE_CLIENT_ID": "old"}));

    let (status, body) = update(&harness, json!({"google_client_id": "new"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        at(&body, "/detail/error"),
        json!("Error updating environment_variables: statement returned no row")
    );
    assert_eq!(harness.written().len(), 1);
    assert!(harness.invalidations().is_empty());
}

#[tokio::test]
async fn reload_database_unavailable_answers_503_and_changes_nothing() {
    let mut harness = Harness::new();
    harness.overlay = Arc::new(FakeOverlay::new(Err(
        ConfigOverlayPortError::DatabaseUnavailable,
    )));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(at(&body, "/error/type"), json!("no_db_connection"));
    assert_eq!(at(&body, "/error/param"), json!("None"));
    assert_eq!(at(&body, "/error/code"), json!("503"));
    assert_eq!(harness.overlay_calls(), 1);
    assert!(harness.written().is_empty());
    assert!(
        !harness
            .environment_values()
            .contains_key("GOOGLE_CLIENT_ID")
    );
    assert!(harness.audit_records().is_empty());
    assert!(harness.updated_rows().is_empty());
}

#[tokio::test]
async fn reload_failure_answers_the_internal_error_and_changes_nothing() {
    let mut harness = Harness::new();
    harness.overlay = Arc::new(FakeOverlay::new(Err(ConfigOverlayPortError::Reload)));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/error/message"), json!("Internal server error"));
    assert_eq!(at(&body, "/error/type"), json!("internal_server_error"));
    assert!(harness.written().is_empty());
    assert!(
        !harness
            .environment_values()
            .contains_key("GOOGLE_CLIENT_ID")
    );
    assert!(harness.audit_records().is_empty());
}

#[tokio::test]
async fn reload_pass_through_failure_answers_the_internal_error() {
    let mut harness = Harness::new();
    harness.overlay = Arc::new(FakeOverlay::new(Err(ConfigOverlayPortError::PassThrough)));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/error/type"), json!("internal_server_error"));
}

#[tokio::test]
async fn update_requires_a_database() {
    let mut harness = Harness::new();
    harness.state.database = None;

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/detail/error"), json!(DATABASE_NOT_CONNECTED));
    assert_eq!(harness.overlay_calls(), 0);
}

#[tokio::test]
async fn update_requires_store_model_in_db() {
    let mut harness = Harness::new();
    harness.state.store_model_in_db = Arc::new(StoreDisabled);

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/detail/error"), json!(STORAGE_DISABLED));
    assert_eq!(harness.overlay_calls(), 0);
}

#[tokio::test]
async fn update_rejects_a_malformed_body_before_the_checks_that_answer_errors() {
    let mut harness = Harness::new();
    harness.state.database = None;

    let (status, body) = update(&harness, json!("not-a-record")).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(at(&body, "/detail/0/type"), json!("value_error"));
    assert_eq!(harness.overlay_calls(), 0);
}

#[tokio::test]
async fn update_answers_a_transport_failure_reading_the_row_as_503() {
    let harness = Harness::with_sso(FakeSso::failing_read(Failure::Unavailable));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(at(&body, "/error/code"), json!("503"));
    assert_eq!(harness.overlay_calls(), 0);
    assert!(harness.written().is_empty());
}

#[tokio::test]
async fn update_answers_a_transport_failure_writing_the_row_as_503_after_publishing() {
    let harness = Harness::with_sso(FakeSso::failing_write(Failure::Unavailable));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(at(&body, "/error/code"), json!("503"));
    // the runtime values were published before the write, exactly as the source orders it
    assert_eq!(
        harness.environment_values().get("GOOGLE_CLIENT_ID"),
        Some(&String::from("id"))
    );
    assert!(harness.audit_records().is_empty());
    assert!(harness.updated_rows().is_empty());
}

#[tokio::test]
async fn update_answers_another_storage_failure_as_the_internal_error() {
    let harness = Harness::with_sso(FakeSso::failing_write(Failure::Other));

    let (status, body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(at(&body, "/error/message"), json!("Internal server error"));
    assert_eq!(at(&body, "/error/type"), json!("internal_server_error"));
    assert!(harness.audit_records().is_empty());
}

#[tokio::test]
async fn update_submits_an_updated_audit_record_with_redacted_before_and_after_images() {
    let harness = Harness::new();
    let secrets = cipher();
    harness.set_sso_row(&json!({
        "google_client_id": "old-id",
        "google_client_secret": sealed(&secrets, "old-secret"),
    }));
    let caller = AuthContext {
        principal: principal("admin-user", Role::PlatformAdmin),
    };

    let (status, _body) = send(
        harness.router(),
        Method::PATCH,
        UPDATE_SSO_SETTINGS_PATH,
        Some(json!({"google_client_secret": "new-secret"})),
        Some(caller),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let records = harness.audit_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].changed_by.as_deref(), Some("admin-user"));
    assert!(records[0].changed_by_api_key.is_none());
    assert_eq!(records[0].action, AuditAction::Updated);
    assert_eq!(records[0].table, AuditTable::SsoConfig);
    assert_eq!(records[0].object_id, "sso_config");
    let before = json_text(records[0].before.as_ref().unwrap());
    assert_eq!(at(&before, "/google_client_id"), json!("old-id"));
    assert_eq!(at(&before, "/google_client_secret"), json!("REDACTED"));
    let after = json_text(records[0].after.as_ref().unwrap());
    assert_eq!(at(&after, "/google_client_secret"), json!("REDACTED"));
    assert_eq!(at(&after, "/google_client_id"), JsonValue::Null);
}

#[tokio::test]
async fn update_falls_back_to_the_proxy_admin_name_without_a_caller() {
    let harness = Harness::new();

    let (status, _body) = update(&harness, json!({"google_client_id": "id"})).await;

    assert_eq!(status, StatusCode::OK);
    let records = harness.audit_records();
    assert_eq!(
        records[0].changed_by.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
}

#[tokio::test]
async fn update_accepts_an_authenticated_non_admin_caller() {
    let harness = Harness::new();
    let caller = AuthContext {
        principal: principal("plain-user", Role::TeamMember),
    };

    let (status, _body) = send(
        harness.router(),
        Method::PATCH,
        UPDATE_SSO_SETTINGS_PATH,
        Some(json!({"google_client_id": "id"})),
        Some(caller),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn update_records_the_presented_api_key_of_the_caller() {
    let harness = Harness::new();
    let caller = AuthContext {
        principal: keyed_principal("admin-user", Role::PlatformAdmin),
    };

    let (status, _body) = send(
        harness.router(),
        Method::PATCH,
        UPDATE_SSO_SETTINGS_PATH,
        Some(json!({"google_client_id": "id"})),
        Some(caller),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let records = harness.audit_records();
    assert!(records[0].changed_by_api_key.is_some());
}
