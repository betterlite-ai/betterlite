use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use crate::ui_settings_routes::patch::{PatchCaller, patch_response};
use crate::ui_settings_routes::ports::UiSettingsConfig as _;
use crate::ui_settings_routes::state::UiSettingsRoutesState;

use super::support::{Harness, json, response_parts, settings, shared_config};

fn admin() -> PatchCaller {
    PatchCaller {
        user_role: "proxy_admin".to_owned(),
        identity: CallerIdentity::default(),
    }
}

fn viewer() -> PatchCaller {
    PatchCaller {
        user_role: "proxy_admin_viewer".to_owned(),
        identity: CallerIdentity::default(),
    }
}

async fn patch(
    state: &UiSettingsRoutesState,
    caller: &PatchCaller,
    body: &str,
) -> (u16, JsonValue) {
    response_parts(patch_response(state, caller, &settings(body)).await).await
}

#[tokio::test]
async fn patch_rejects_non_admins_before_the_database_check() {
    let harness = Harness::new(None, "{}", true);
    let state = UiSettingsRoutesState {
        store: None,
        ..harness.state.clone()
    };
    let (status, body) = patch(&state, &viewer(), r#"{"enable_chat_ui": false}"#).await;
    assert_eq!(status, 403);
    assert_eq!(
        body,
        json(r#"{"detail": "Only proxy admins can update UI settings."}"#)
    );
}

#[tokio::test]
async fn patch_requires_a_database_then_storage() {
    let harness = Harness::new(None, "{}", true);
    let state = UiSettingsRoutesState {
        store: None,
        ..harness.state.clone()
    };
    let (status, body) = patch(&state, &admin(), r#"{"enable_chat_ui": false}"#).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        json(r#"{"detail": {"error": "Database not connected. Please connect a database."}}"#)
    );
    let harness = Harness::new(None, "{}", false);
    let (status, body) = patch(&harness.state, &admin(), r#"{"enable_chat_ui": false}"#).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        json(
            r#"{"detail": {"error": "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature."}}"#
        )
    );
}

#[tokio::test]
async fn patch_merges_partial_fields_and_keeps_stored_extras() {
    let harness = Harness::new(
        Some(r#"{"enable_chat_ui": true, "extra_unknown": {"nested": [1]}}"#),
        "{}",
        true,
    );
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"disable_agents_for_internal_users": true}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body["message"],
        json(r#""UI settings updated successfully""#)
    );
    assert_eq!(body["status"], json(r#""success""#));
    assert_eq!(
        body["settings"],
        json(
            r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": true, "extra_unknown": {"nested": [1]}}"#
        )
    );
    let writes = harness.store.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        settings(&writes[0]),
        settings(
            r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": true, "extra_unknown": {"nested": [1]}}"#
        )
    );
    let cached = harness.cache.calls();
    assert_eq!(
        cached[0].0,
        settings(r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": true}"#)
    );
    assert_eq!(cached[0].1.to_bits(), 600.0_f64.to_bits());
    let audits = harness.audit.calls();
    assert_eq!(audits.len(), 1);
    assert_eq!(
        audits[0].0,
        settings(r#"{"enable_chat_ui": true, "extra_unknown": {"nested": [1]}}"#)
    );
    assert_eq!(audits[0].1, settings(&writes[0]));
    assert_eq!(
        harness
            .config
            .general_settings()
            .get("disable_agents_for_internal_users"),
        Some(&json("true"))
    );
}

#[tokio::test]
async fn patch_reads_a_string_encoded_row() {
    let harness = Harness::new(
        Some(r#""{\"enable_chat_ui\": true, \"extra_unknown\": 1}""#),
        "{}",
        true,
    );
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"disable_agents_for_internal_users": true}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body["settings"],
        json(
            r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": true, "extra_unknown": 1}"#
        )
    );
}

#[tokio::test]
async fn patch_accepts_matching_derived_echoes_and_numeric_booleans() {
    let harness = Harness::with_parts(None, shared_config("{}", true), true, true);
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"enable_ptu_cost_attribution": 1, "apply_user_budget_to_team_keys": false, "enable_chat_ui": true}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["settings"], json(r#"{"enable_chat_ui": true}"#));
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"enable_ptu_cost_attribution": true, "apply_user_budget_to_team_keys": 0}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["settings"], json(r#"{"enable_chat_ui": true}"#));
}

#[tokio::test]
async fn patch_rejects_changed_derived_fields_sorted() {
    let harness = Harness::with_parts(None, shared_config("{}", true), true, false);
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"enable_ptu_cost_attribution": false, "apply_user_budget_to_team_keys": true}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        json(
            r#"{"detail": "Setting(s) ['apply_user_budget_to_team_keys', 'enable_ptu_cost_attribution'] are derived from the deployment environment and cannot be changed from the UI."}"#
        )
    );
    assert!(harness.store.writes().is_empty());
}

#[tokio::test]
async fn patch_rejects_unsupported_team_fields_with_sorted_names() {
    let harness = Harness::new(None, "{}", true);
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"team_admin_editable_team_fields": ["zeta", "max_budget", "aaa"]}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(
        body,
        json(
            r#"{"detail": {"error": "team_admin_editable_team_fields does not support ['aaa', 'zeta']. Supported fields: ['max_budget', 'member_key_budgets', 'projects', 'rpm_limit', 'tpm_limit']."}}"#
        )
    );
}

#[tokio::test]
async fn patch_rejects_enterprise_fields_after_validation() {
    let harness = Harness::new(None, "{}", true);
    let (status, body) = patch(&harness.state, &admin(), r#"{"enable_projects_ui": true}"#).await;
    assert_eq!(status, 403);
    assert_eq!(
        body,
        json(
            r#"{"detail": {"error": "Setting(s) ['enable_projects_ui'] are a LiteLLM Enterprise feature and are not available on this build."}}"#
        )
    );
    let (status, _body) = patch(
        &harness.state,
        &admin(),
        r#"{"enable_chat_ui": 2, "enable_projects_ui": true}"#,
    )
    .await;
    assert_eq!(status, 422);
}

#[tokio::test]
async fn patch_answers_422_with_public_validation_issues() {
    let harness = Harness::new(None, "{}", true);
    let (status, body) = patch(&harness.state, &admin(), r#"{"enable_chat_ui": 2}"#).await;
    assert_eq!(status, 422);
    assert_eq!(
        body,
        json(
            r#"{"detail": [{"type": "bool_parsing", "loc": ["enable_chat_ui"], "msg": "Input should be a valid boolean, unable to interpret input"}]}"#
        )
    );
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"enabled_ui_pages_internal_users": 5}"#,
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(body["detail"][0]["type"], json(r#""list_type""#));
    assert_eq!(
        body["detail"][0]["loc"],
        json(r#"["enabled_ui_pages_internal_users"]"#)
    );
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"team_admin_editable_team_fields": "abc"}"#,
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        body["detail"][0],
        json(
            r#"{"type": "sequence_str", "loc": ["team_admin_editable_team_fields"], "msg": "'str' instances are not allowed as a Sequence value"}"#
        )
    );
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"team_admin_editable_team_fields": [1]}"#,
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(
        body["detail"][0],
        json(
            r#"{"type": "string_type", "loc": ["team_admin_editable_team_fields", 0], "msg": "Input should be a valid string"}"#
        )
    );
}

#[tokio::test]
async fn patch_does_not_apply_runtime_when_the_upsert_fails() {
    let harness = Harness::new(None, "{}", true);
    harness.store.deny_writes();
    let (status, body) = patch(
        &harness.state,
        &admin(),
        r#"{"disable_agents_for_internal_users": true}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(body["error"]["type"], json(r#""internal_server_error""#));
    assert!(harness.cache.calls().is_empty());
    assert!(harness.audit.calls().is_empty());
    assert_eq!(
        harness
            .config
            .general_settings()
            .get("disable_agents_for_internal_users"),
        None
    );
}

#[tokio::test]
async fn patch_does_not_reject_config_owned_fields() {
    let harness = Harness::new(None, r#"{"enable_chat_ui": true}"#, true);
    let (status, body) = patch(&harness.state, &admin(), r#"{"enable_chat_ui": false}"#).await;
    assert_eq!(status, 200);
    assert_eq!(body["settings"], json(r#"{"enable_chat_ui": false}"#));
    assert_eq!(
        harness.config.general_settings().get("enable_chat_ui"),
        Some(&json("true"))
    );
    assert_eq!(
        harness.cache.calls()[0].0,
        settings(r#"{"enable_chat_ui": false}"#)
    );
}
