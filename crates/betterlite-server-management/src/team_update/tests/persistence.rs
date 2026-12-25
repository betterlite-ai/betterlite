use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::Decimal;

use super::support::{FakeFlag, Recorded, Scenario, auth, json, team};
use crate::team_update::execute::TeamUpdateResponse;
use crate::team_update::steps::columns;

fn object(text: &str) -> JsonData {
    serde_json::from_str(text).expect("stored JSON text")
}

fn written_metadata(scenario: &Scenario) -> JsonData {
    let records = scenario.fake.records();
    let written = records.written.expect("the team write");
    match written.get("metadata") {
        Some(JsonData::String(text)) => object(text),
        Some(value) => value.clone(),
        None => JsonData::Null,
    }
}

fn written_text(scenario: &Scenario, key: &str) -> Option<String> {
    let records = scenario.fake.records();
    let written = records.written?;
    match written.get(key) {
        Some(JsonData::String(text)) => Some(text.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

#[tokio::test]
async fn omitted_metadata_skips_validator() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    let records = scenario.fake.records();
    assert!(!records.calls.iter().any(|call| call == "validate_metadata"));
    assert!(
        records
            .written
            .is_some_and(|kv| !kv.contains_key("metadata"))
    );
}

#[tokio::test]
async fn submitted_metadata_stripped() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"owner":"bob","team_member_budget_id":"evil"}}"#)
        .call()
        .await
        .expect("the update lands");
    let records = scenario.fake.records();
    let validated = records.validated_metadata.expect("the validator ran");
    let JsonData::Object(fields) = validated else {
        panic!("the validator sees an object");
    };
    assert!(!fields.contains_key("team_member_budget_id"));
    assert_eq!(
        fields.get("owner"),
        Some(&JsonData::String("bob".to_owned()))
    );
    let Recorded::Captured(existing) = records.validated_existing_metadata else {
        panic!("the stored metadata");
    };
    let JsonData::Object(existing_fields) = existing.expect("stored metadata") else {
        panic!("stored metadata is an object");
    };
    assert!(!existing_fields.contains_key("team_member_budget_id"));
}

#[tokio::test]
async fn metadata_preserves_server_id() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"owner":"bob"}}"#)
        .call()
        .await
        .expect("the update lands");
    let JsonData::Object(fields) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    assert_eq!(
        fields.get("team_member_budget_id"),
        Some(&JsonData::String("budget-old".to_owned()))
    );
}

#[tokio::test]
async fn metadata_null_not_restored() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","metadata":null}"#)
        .call()
        .await
        .expect("a null metadata clears the column");
    let records = scenario.fake.records();
    assert_eq!(records.validated_metadata, Some(JsonData::Null));
    let written = records.written.expect("the team write");
    assert_eq!(written.get("metadata"), Some(&JsonData::Null));
}

#[tokio::test]
async fn member_limit_upsert() {
    let mut scenario = Scenario::new();
    scenario.fake.budget_id = Some("budget-new".to_owned());
    scenario
        .run(r#"{"team_id":"team-1","team_member_budget":10,"team_member_rpm_limit":5}"#)
        .call()
        .await
        .expect("the member budget is upserted");
    let records = scenario.fake.records();
    let limits = records.member_limits.expect("the limits reach the helper");
    assert_eq!(
        limits.team_member_budget,
        Some(Amount(Decimal::from(10_i32)))
    );
    assert_eq!(limits.team_member_rpm_limit, Some(5));
    let (team_id, user_ids, budget_id) = records.backfilled.expect("the roster is backfilled");
    assert_eq!(team_id, "team-1");
    assert_eq!(user_ids, vec!["alice".to_owned()]);
    assert_eq!(budget_id, "budget-new");
    assert_eq!(
        records.evicted.expect("the caches are evicted").1,
        vec!["alice".to_owned()]
    );
    let written = records.written.expect("the team write");
    assert!(!written.contains_key("team_member_budget"));
    assert!(!written.contains_key("team_member_rpm_limit"));
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    assert_eq!(
        metadata.get("team_member_budget_id"),
        Some(&JsonData::String("budget-new".to_owned()))
    );
}

#[tokio::test]
async fn member_limits_all_null() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","team_member_budget":null}"#)
        .call()
        .await
        .expect("all-null limits clear the row");
    let records = scenario.fake.records();
    assert!(
        records
            .calls
            .iter()
            .any(|call| call == "clear_member_budget")
    );
    assert!(
        !records
            .calls
            .iter()
            .any(|call| call == "upsert_member_budget")
    );
    let written = records.written.expect("the team write");
    assert!(!written.contains_key("team_member_budget"));
}

#[tokio::test]
async fn backfill_before_team_write() {
    let mut scenario = Scenario::new();
    scenario.fake.budget_id = Some("budget-new".to_owned());
    scenario
        .run(r#"{"team_id":"team-1","team_member_budget":10}"#)
        .call()
        .await
        .expect("the update lands");
    let calls = scenario.fake.records().calls;
    let upsert = calls
        .iter()
        .position(|call| call == "upsert_member_budget")
        .expect("upsert");
    let backfill = calls
        .iter()
        .position(|call| call == "backfill_member_budgets")
        .expect("backfill");
    let evict = calls
        .iter()
        .position(|call| call == "evict_member_caches")
        .expect("evict");
    let write = calls
        .iter()
        .position(|call| call == "write_team")
        .expect("write");
    assert!(upsert < backfill && backfill < evict && evict < write);
}

#[tokio::test]
async fn unchanged_budget_clock() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    let written = scenario.fake.records().written.expect("the team write");
    assert!(!written.contains_key("budget_duration"));
    assert!(!written.contains_key("budget_reset_at"));
}

#[tokio::test]
async fn cleared_budget_clock() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","budget_duration":null}"#)
        .call()
        .await
        .expect("a null duration clears the reset");
    let written = scenario.fake.records().written.expect("the team write");
    assert_eq!(written.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(written.get("budget_reset_at"), Some(&JsonData::Null));
}

#[tokio::test]
async fn budget_windows_initialized() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","budget_limits":[{"budget_duration":"1d","max_budget":10}]}"#)
        .call()
        .await
        .expect("the window is stored");
    let text = written_text(&scenario, "budget_limits").expect("budget_limits is stored as text");
    let JsonData::Array(windows) = object(&text) else {
        panic!("budget_limits holds a list");
    };
    let JsonData::Object(window) = &windows[0] else {
        panic!("a window is an object");
    };
    assert_eq!(
        window.get("reset_at"),
        Some(&JsonData::String("2026-05-02T00:00:00+00:00".to_owned()))
    );
}

#[tokio::test]
async fn mcp_wildcard_grant() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::DenyMcp);
    let error = scenario
        .run(r#"{"team_id":"team-1","object_permission":{"mcp_servers":["*"]}}"#)
        .call()
        .await
        .expect_err("a wildcard grant is denied");
    assert_eq!(error.status_code(), 403);
    assert!(
        !scenario
            .fake
            .records()
            .calls
            .iter()
            .any(|call| call == "write_team")
    );
    scenario.fake.flags.remove(&FakeFlag::DenyMcp);
    scenario
        .run(r#"{"team_id":"team-1","object_permission":{"mcp_servers":["*"]}}"#)
        .call()
        .await
        .expect("a proxy admin grants the wildcard");
    let records = scenario.fake.records();
    assert_eq!(
        records.guarded_servers,
        Recorded::Captured(Some(vec!["*".to_owned()]))
    );
    assert_eq!(records.guarded_is_admin, Some(true));
    assert_eq!(
        records
            .written
            .as_ref()
            .and_then(|kv| kv.get("object_permission_id")),
        Some(&JsonData::String("perm-new".to_owned()))
    );
}

#[tokio::test]
async fn object_permission_null_skip() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","object_permission":null}"#)
        .call()
        .await
        .expect("a null permission removes the link");
    let records = scenario.fake.records();
    assert!(!records.calls.iter().any(|call| call == "guard_mcp_grant"));
    assert!(
        records
            .calls
            .iter()
            .any(|call| call == "update_object_permission")
    );
    let written = records.written.expect("the team write");
    assert!(!written.contains_key("object_permission"));
    assert!(!written.contains_key("object_permission_id"));
}

#[tokio::test]
async fn callback_ciphertext_stored() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::Seal);
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"logging":[{"callback_vars":{"AWS_SECRET_ACCESS_KEY":"plain-secret"}}]}}"#)
        .call()
        .await
        .expect("the update lands");
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    let JsonData::Array(logging) = metadata.get("logging").expect("logging entries") else {
        panic!("logging is a list");
    };
    let JsonData::Object(entry) = &logging[0] else {
        panic!("a logging entry is an object");
    };
    let JsonData::Object(vars) = entry.get("callback_vars").expect("callback vars") else {
        panic!("callback_vars is an object");
    };
    assert_eq!(
        vars.get("AWS_SECRET_ACCESS_KEY"),
        Some(&JsonData::String("sealed:plain-secret".to_owned()))
    );
}

#[tokio::test]
async fn callback_cipher_failure_fallback() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::CipherFails);
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"callback_settings":{"callback_vars":{"AWS_SECRET_ACCESS_KEY":"plain-secret"}}}}"#)
        .call()
        .await
        .expect("a failing cipher keeps the plaintext and the update lands");
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    let JsonData::Object(settings) = metadata.get("callback_settings").expect("settings") else {
        panic!("callback_settings is an object");
    };
    let JsonData::Object(vars) = settings.get("callback_vars").expect("vars") else {
        panic!("callback_vars is an object");
    };
    assert_eq!(
        vars.get("AWS_SECRET_ACCESS_KEY"),
        Some(&JsonData::String("plain-secret".to_owned()))
    );
}

#[tokio::test]
async fn callback_ciphertext_unchanged() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::Seal);
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"callback_settings":{"callback_vars":{"AWS_SECRET_ACCESS_KEY":"sealed:already"}}}}"#)
        .call()
        .await
        .expect("the update lands");
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    let JsonData::Object(settings) = metadata.get("callback_settings").expect("settings") else {
        panic!("callback_settings is an object");
    };
    let JsonData::Object(vars) = settings.get("callback_vars").expect("vars") else {
        panic!("callback_vars is an object");
    };
    assert_eq!(
        vars.get("AWS_SECRET_ACCESS_KEY"),
        Some(&JsonData::String("sealed:already".to_owned()))
    );
}

#[tokio::test]
async fn aliases_before_team_write() {
    let mut scenario = Scenario::new();
    scenario.fake.model_id = Some(9);
    scenario
        .run(r#"{"team_id":"team-1","model_aliases":{"gpt4":"gpt-4"}}"#)
        .call()
        .await
        .expect("the alias table is written");
    let records = scenario.fake.records();
    let alias = records
        .calls
        .iter()
        .position(|call| call == "update_model_aliases")
        .expect("alias");
    let write = records
        .calls
        .iter()
        .position(|call| call == "write_team")
        .expect("write");
    assert!(alias < write);
    assert_eq!(records.aliases_model_id, Recorded::Captured(Some(7)));
    let written = records.written.expect("the team write");
    assert!(!written.contains_key("model_aliases"));
    assert_eq!(
        written.get("model_id"),
        Some(&JsonData::Number(serde_json::Number::from(9_i32)))
    );
}

#[tokio::test]
async fn router_json_storage() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","router_settings":{"weights":{"gpt-4":{"dep-1":1}}}}"#)
        .call()
        .await
        .expect("router settings are stored as text");
    let text = written_text(&scenario, "router_settings").expect("router_settings is text");
    let JsonData::Object(settings) = object(&text) else {
        panic!("router_settings holds an object");
    };
    assert!(settings.contains_key("weights"));
}

#[tokio::test]
async fn missing_written_row_400() {
    let mut scenario = Scenario::new();
    scenario.fake.flags.insert(FakeFlag::EmptyRow);
    let error = scenario
        .run(r#"{"team_id":"team-1"}"#)
        .call()
        .await
        .expect_err("an absent written row is a 400");
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.message(), "Team doesn't exist. Got=None");
    let calls = scenario.fake.records().calls;
    assert!(!calls.iter().any(|call| call == "refresh_cache"));
    assert!(!calls.iter().any(|call| call == "schedule_audit"));
}

#[tokio::test]
async fn sync_before_cache_refresh() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    let calls = scenario.fake.records().calls;
    let write = calls
        .iter()
        .position(|call| call == "write_team")
        .expect("write");
    let sync = calls
        .iter()
        .position(|call| call == "sync_access_groups")
        .expect("sync");
    let refresh = calls
        .iter()
        .position(|call| call == "refresh_cache")
        .expect("refresh");
    assert!(write < sync && sync < refresh);
}

#[tokio::test]
async fn audit_after_refresh() {
    let scenario = Scenario::new();
    scenario
        .run_changed_by(
            r#"{"team_id":"team-1","team_alias":"Renamed"}"#,
            Some("admin"),
        )
        .call()
        .await
        .expect("the update lands");
    let records = scenario.fake.records();
    let refresh = records
        .calls
        .iter()
        .position(|call| call == "refresh_cache")
        .expect("refresh");
    let audit = records
        .calls
        .iter()
        .position(|call| call == "schedule_audit")
        .expect("audit");
    assert!(refresh < audit);
    let (team_id, before, after, changed_by) = records.audits.first().expect("an audit entry");
    assert_eq!(team_id, "team-1");
    assert!(before.contains("Team One"), "{before}");
    assert_eq!(changed_by.as_deref(), Some("admin"));
    let written = records.written.expect("the team write");
    assert_eq!(
        after,
        &serde_json::to_string(&written).expect("the stored patch serializes")
    );
}

// every team column the update can write, so a dropped name fails its own column test
const ALL_COLUMNS: &str = r#"{
    "team_id": "team-1",
    "team_alias": "Team One",
    "organization_id": "org-1",
    "object_permission_id": "perm-1",
    "members_with_roles": [{"user_id": "alice", "role": "user"}],
    "metadata": {"owner": "alice"},
    "max_budget": 100,
    "soft_budget": 50,
    "models": ["gpt-4"],
    "max_parallel_requests": 2,
    "tpm_limit": 3,
    "rpm_limit": 4,
    "tpd_limit": 5,
    "budget_duration": "1d",
    "budget_reset_at": "2026-05-02T00:00:00Z",
    "blocked": true,
    "router_settings": {"weights": {"gpt-4": {"dep-1": 1}}},
    "team_member_permissions": ["/team/update"],
    "access_group_ids": ["group-1"],
    "policies": ["policy-1"],
    "default_team_member_models": ["gpt-4"],
    "budget_limits": [{"budget_duration": "1d"}],
    "model_id": 7,
    "model_max_budget": {"gpt-4": {"max_budget": 10}},
    "model_spend": {"gpt-4": 1.5}
}"#;

#[test]
fn all_columns_map_to_their_kinds() {
    let JsonData::Object(kv) = json(ALL_COLUMNS) else {
        panic!("the fixture is an object");
    };
    let written = columns::team_write_values(&kv).expect("every team field encodes");
    assert_eq!(written.len(), 25);
    assert_eq!(
        written.get(&TeamColumn::TeamAlias),
        Some(&TokenValue::Text("Team One".to_owned()))
    );
    assert_eq!(
        written.get(&TeamColumn::MaxBudget),
        Some(&TokenValue::Number(Decimal::from(100_i32)))
    );
    assert_eq!(
        written.get(&TeamColumn::TpmLimit),
        Some(&TokenValue::Integer(3))
    );
    assert_eq!(
        written.get(&TeamColumn::Blocked),
        Some(&TokenValue::Bool(true))
    );
    assert_eq!(
        written.get(&TeamColumn::Models),
        Some(&TokenValue::TextArray(vec!["gpt-4".to_owned()]))
    );
    assert!(matches!(
        written.get(&TeamColumn::Metadata),
        Some(TokenValue::Json(_))
    ));
}

#[tokio::test]
async fn metadata_identity_fields_from_auth() {
    let mut scenario = Scenario::new();
    scenario.auth = auth(&[
        ("user_id", "alice"),
        ("user_email", ""),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ]);
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"owner":"bob"}}"#)
        .call()
        .await
        .expect("the metadata validator runs");
    let records = scenario.fake.records();
    assert_eq!(
        records.validated_user_id,
        Recorded::Captured(Some("alice".to_owned()))
    );
    assert_eq!(records.validated_user_email, Recorded::Captured(None));
    assert_eq!(
        records.validated_user_role,
        Recorded::Captured(Some("proxy_admin".to_owned()))
    );
}

#[tokio::test]
async fn metadata_backed_field_copies_stored_metadata() {
    let scenario = Scenario::new();
    scenario
        .run(r#"{"team_id":"team-1","allowed_passthrough_routes":["/v1/chat/completions"]}"#)
        .call()
        .await
        .expect("the proxy admin sets the route grant");
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    assert_eq!(
        metadata.get("owner"),
        Some(&JsonData::String("alice".to_owned()))
    );
    assert!(matches!(
        metadata.get("allowed_passthrough_routes"),
        Some(JsonData::Array(_))
    ));
}

#[tokio::test]
async fn submitted_metadata_survives_member_fields() {
    let mut scenario = Scenario::new();
    scenario.fake.budget_id = Some("budget-new".to_owned());
    scenario
        .run(r#"{"team_id":"team-1","metadata":{"owner":"bob"},"team_member_budget":10}"#)
        .call()
        .await
        .expect("the update lands");
    let JsonData::Object(metadata) = written_metadata(&scenario) else {
        panic!("the stored metadata is an object");
    };
    assert_eq!(
        metadata.get("owner"),
        Some(&JsonData::String("bob".to_owned()))
    );
    assert_eq!(
        metadata.get("team_member_budget_id"),
        Some(&JsonData::String("budget-new".to_owned()))
    );
}

#[tokio::test]
async fn empty_budget_id_skips_backfill() {
    let mut scenario = Scenario::new();
    scenario.fake.budget_id = Some(String::new());
    scenario
        .run(r#"{"team_id":"team-1","team_member_budget":10}"#)
        .call()
        .await
        .expect("an empty budget id leaves the roster alone");
    let records = scenario.fake.records();
    assert!(
        !records
            .calls
            .iter()
            .any(|call| call == "backfill_member_budgets")
    );
    assert!(
        !records
            .calls
            .iter()
            .any(|call| call == "evict_member_caches")
    );
}

#[tokio::test]
async fn response_nested_row() {
    let mut scenario = Scenario::new();
    scenario.fake.row = Some(team(
        r#"{"team_id":"team-1","litellm_model_table":{"id":9,"created_by":"admin","updated_by":"admin"},"object_permission":{"object_permission_id":"perm-1"}}"#,
    ));
    let response: TeamUpdateResponse = scenario
        .run(r#"{"team_id":"team-1","team_alias":"Renamed"}"#)
        .call()
        .await
        .expect("the update lands");
    let text = serde_json::to_string(&response).expect("the response serializes");
    let JsonData::Object(document) = object(&text) else {
        panic!("the response is an object");
    };
    assert_eq!(
        document.get("team_id"),
        Some(&JsonData::String("team-1".to_owned()))
    );
    assert!(matches!(document.get("data"), Some(JsonData::Object(_))));
    let Some(JsonData::Object(data)) = document.get("data") else {
        panic!("the data field is the row");
    };
    assert!(matches!(
        data.get("litellm_model_table"),
        Some(JsonData::Object(_))
    ));
    assert!(matches!(
        data.get("object_permission"),
        Some(JsonData::Object(_))
    ));
}
