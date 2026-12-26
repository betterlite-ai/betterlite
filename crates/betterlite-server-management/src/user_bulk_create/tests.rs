#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_group;

use crate::bulk_user_write::ports::UserTableActions as _;
use crate::bulk_user_write::user_row::UserRow;
use crate::user_fields::new_user::update_new_user_params;

#[test]
fn preparation_preserves_configured_role() {
    let defaults = DefaultUserParams {
        values: serde_json::from_str(r#"{"user_role":"custom_internal_role"}"#).unwrap(),
    };
    let mut fields = BTreeMap::from([
        (
            "user_id".to_owned(),
            JsonData::String("new-user".to_owned()),
        ),
        ("user_role".to_owned(), JsonData::Null),
        ("auto_create_key".to_owned(), JsonData::Bool(false)),
    ]);
    update_new_user_params(&Settings::default(), Some(&defaults), &mut fields, None);
    assert_eq!(
        fields.get("user_role"),
        Some(&JsonData::String("custom_internal_role".to_owned()))
    );
    // Bulk preparation validates the defaulted data with _UserRow, whose role is str | None.
    let row: UserRow = decode_group(&fields).unwrap();
    assert_eq!(row.user_id, "new-user");
    assert_eq!(row.user_role.as_deref(), Some("custom_internal_role"));
}

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;
use uuid::Uuid;

use super::fixtures::types::{Answer, Input};
use super::fixtures::world::{State, World};
use super::partition::requested_teams;
use crate::proxy_request_contracts::user::TeamUserRole;
use crate::user_contracts::bulk_new::{BulkNewUserItem, BulkNewUserRequest};
use betterlite_auth::user_roles::UserRole;

async fn answer(body: &str) -> Answer {
    let input: Input = serde_json::from_str(body).unwrap();
    let world = World {
        input,
        state: Arc::new(Mutex::new(State::default())),
        database: None,
    };
    world.run().await.unwrap()
}

#[tokio::test]
async fn empty_batch() {
    let result = answer("{}").await;
    assert_eq!(result.events, ["count"]);
    let response = result.response.unwrap();
    assert!(response.data.is_empty());
    assert_eq!(
        (
            response.meta.total_requested,
            response.meta.created,
            response.meta.failed
        ),
        (0, 0, 0)
    );
}

#[test]
fn request_contract_handoff() {
    let empty = serde_json::from_str(r#"{"users":[]}"#).unwrap();
    BulkNewUserRequest::from_value(&empty).unwrap_err();
    BulkNewUserItem::from_value(&serde_json::from_str(r#"{"password":"secret"}"#).unwrap())
        .unwrap_err();
    BulkNewUserItem::from_value(&serde_json::from_str(r#"{"send_invite_email":true}"#).unwrap())
        .unwrap_err();
    let item = BulkNewUserItem::from_value(&serde_json::from_str("{}").unwrap()).unwrap();
    assert!(!item.request.auto_create_key);
}

#[tokio::test]
async fn falsey_id_uuid() {
    let result = answer(r#"{"users":[{}, {"user_id":null}, {"user_id":""}]}"#).await;
    let ids = result
        .response
        .unwrap()
        .data
        .into_iter()
        .map(|row| Uuid::parse_str(&row.user_id.unwrap()))
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(result.persisted.len(), 3);
}

#[tokio::test]
async fn email_empty_whitespace_case() {
    let result = answer(r#"{"users":[{"user_id":"a","user_email":""},{"user_id":"b","user_email":""},{"user_id":"c","user_email":"  "},{"user_id":"d","user_email":" "},{"user_id":"e","user_email":" A@X "},{"user_id":"f","user_email":"a@x"}]}"#).await;
    let response = result.response.unwrap();
    assert_eq!(response.meta.created, 4);
    assert_eq!(
        response
            .data
            .iter()
            .map(|row| row.success)
            .collect::<Vec<_>>(),
        [true, true, true, false, true, false]
    );
    assert_eq!(
        response.data[3].error.as_deref(),
        Some("Duplicate user_email in request:  ")
    );
}

#[tokio::test]
async fn duplicate_id_before_email() {
    let result = answer(
        r#"{"users":[{"user_id":"a","user_email":"a@x"},{"user_id":"a","user_email":"A@X"}]}"#,
    )
    .await;
    let response = result.response.unwrap();
    assert_eq!(
        response.data[1].error.as_deref(),
        Some("Duplicate user_id in request: a")
    );
    assert_eq!(response.meta.created, 1);
}

#[tokio::test]
async fn invalid_first_reserves_identity() {
    let result = answer(r#"{"users":[{"user_id":"a","user_email":"a@x","budget_duration":"broken"},{"user_id":"a"},{"user_id":"b","user_email":" A@X "}]}"#).await;
    let response = result.response.unwrap();
    assert_eq!(response.meta.failed, 3);
    assert_eq!(
        response.data[1].error.as_deref(),
        Some("Duplicate user_id in request: a")
    );
    assert_eq!(
        response.data[2].error.as_deref(),
        Some("Duplicate user_email in request:  A@X ")
    );
    assert_eq!(result.events, ["count"]);
}

#[tokio::test]
async fn admin_role_row_error() {
    let result = answer(r#"{"caller_role":"internal_user","users":[{"user_id":"a","user_role":"proxy_admin"},{"user_id":"b","user_role":"proxy_admin_viewer"},{"user_id":"c"}]}"#).await;
    let response = result.response.unwrap();
    assert_eq!(response.meta.created, 1);
    assert!(
        response.data[0]
            .error
            .as_ref()
            .unwrap()
            .contains("proxy_admin")
    );
    assert!(
        response.data[1]
            .error
            .as_ref()
            .unwrap()
            .contains("proxy_admin_viewer")
    );
    assert!(
        response.data[1]
            .error
            .as_ref()
            .unwrap()
            .contains("internal_user")
    );
}

#[tokio::test]
async fn row_validation_error_order() {
    let result = answer(r#"{"caller_role":"internal_user","users":[{"user_id":"a","permissions":{},"budget_duration":"broken"},{"user_id":"b","permissions":null},{"user_id":"c"}]}"#).await;
    let rows = result.response.unwrap().data;
    assert!(rows[0].error.as_ref().unwrap().contains("budget_duration"));
    assert!(rows[1].error.as_ref().unwrap().contains("permissions"));
    assert!(rows[2].success);
}

#[tokio::test]
async fn team_selector_precedence() {
    let result = answer(r#"{"users":[{"user_id":"a","team_id":"","teams":["ignored"]}],"defaults":{"teams":["default"]},"teams":[{"team_id":""}]}"#).await;
    assert_eq!(
        result.response.unwrap().data[0].teams.as_ref().unwrap(),
        &[String::new()]
    );
    assert!(result.events.contains(&"teams:".to_owned()));
}

#[tokio::test]
async fn explicit_empty_teams() {
    let result =
        answer(r#"{"users":[{"user_id":"a","teams":[]}],"defaults":{"teams":["missing"]}}"#).await;
    assert_eq!(
        result.response.unwrap().data[0].teams.as_ref().unwrap(),
        &Vec::<String>::new()
    );
    assert!(
        !result
            .events
            .iter()
            .any(|event| event.starts_with("teams:"))
    );
}

#[test]
fn default_team_records() {
    let defaults = DefaultUserParams { values: serde_json::from_str(r#"{"teams":[{"team_id":"t","user_role":"admin","max_budget_in_team":0},{"team_id":"t"}]}"#).unwrap() };
    let item = BulkNewUserItem::from_value(&serde_json::from_str("{}").unwrap()).unwrap();
    let teams = requested_teams(&item, Some(&defaults)).unwrap();
    assert_eq!(teams.len(), 2);
    assert_eq!(teams[0].user_role, TeamUserRole::Admin);
    assert_eq!(teams[0].max_budget_in_team.unwrap().0, Decimal::ZERO);
    assert_eq!(teams[1].user_role, TeamUserRole::User);
    assert_eq!(teams[1].max_budget_in_team, None);
}

#[tokio::test]
async fn malformed_default_aborts() {
    let result =
        answer(r#"{"users":[{"user_id":"a"}],"defaults":{"teams":[{"user_role":"admin"}]}}"#).await;
    assert!(result.response.is_none());
    assert!(result.failure.unwrap().contains("team_id"));
    assert!(result.events.is_empty());
}

#[tokio::test]
async fn set_queries_and_empty_skip() {
    let result = answer(r#"{"users":[{"user_id":"b","user_email":"B@X","teams":["t","t"]},{"user_id":"a","user_email":"a@x","teams":["t"]}],"teams":[{"team_id":"t"}]}"#).await;
    assert_eq!(
        &result.events[..4],
        ["ids:a,b", "emails:B@X,a@x:insensitive", "teams:t", "count"]
    );
    assert_eq!(
        result
            .events
            .iter()
            .filter(|event| *event == "roster:t")
            .count(),
        1
    );
}

#[tokio::test]
async fn original_email_query_spacing() {
    let result = answer(r#"{"users":[{"user_id":"new","user_email":" A@X "}],"stored":[{"user_id":"old","user_email":"a@x"}]}"#).await;
    assert_eq!(result.response.unwrap().meta.created, 1);
    assert_eq!(result.events[1], "emails: A@X :insensitive");
}

#[tokio::test]
async fn conflict_precedence() {
    let result = answer(r#"{"users":[{"user_id":"a","user_email":"a@x","teams":["missing"]},{"user_id":"new","user_email":"b@x","teams":["missing"]}],"stored":[{"user_id":"a","user_email":"a@x"},{"user_id":"b","user_email":"B@X"}]}"#).await;
    let rows = result.response.unwrap().data;
    assert_eq!(rows[0].error.as_deref(), Some("User id=a already exists"));
    assert_eq!(
        rows[1].error.as_deref(),
        Some("User email=b@x already exists")
    );
    assert_eq!(result.events.last().unwrap(), "count");
}

#[tokio::test]
async fn unusable_team_errors() {
    let result = answer(r#"{"caller_role":"internal_user","users":[{"user_id":"a","teams":["missing","denied","missing"]}],"teams":[{"team_id":"denied"}]}"#).await;
    assert_eq!(
        result.response.unwrap().data[0].error.as_deref(),
        Some(
            "Team id=missing does not exist; Call not allowed. User not proxy admin OR team admin. team_id=denied; Team id=missing does not exist"
        )
    );
    assert!(result.persisted.is_empty());
}

#[rstest]
#[case::ids("ids")]
#[case::emails("emails")]
#[case::teams("teams")]
#[case::count("count")]
#[tokio::test]
async fn preflight_query_failure(#[case] step: &str) {
    let result = answer(&format!(r#"{{"users":[{{"user_id":"a","user_email":"a@x","teams":["t"]}}],"teams":[{{"team_id":"t"}}],"failures":{{"{step}":[""]}}}}"#)).await;
    assert!(result.response.is_none());
    assert!(result.failure.is_some());
    assert!(result.persisted.is_empty());
    assert!(
        !result
            .events
            .iter()
            .any(|event| event.starts_with("prepare:"))
    );
}

#[tokio::test]
async fn billable_count_before_prepare() {
    let result = answer(r#"{"users":[{"user_id":"b"},{"user_id":"a"}]}"#).await;
    assert_eq!(
        &result.events[..4],
        ["ids:a,b", "count", "prepare:b", "prepare:a"]
    );
}

#[tokio::test]
async fn native_bulk_users_no_license_seat_cap() {
    let result =
        answer(r#"{"users":[{"user_id":"a"},{"user_id":"b"}],"billable":18446744073709551615}"#)
            .await;
    assert_eq!(result.response.unwrap().meta.created, 2);
    assert_eq!(result.persisted, ["a", "b"]);
    assert!(result.failure.is_none());
}

#[tokio::test]
async fn mit_no_license_cap() {
    let result = answer(r#"{"users":[{"user_id":"a"}],"billable":1000000}"#).await;
    assert_eq!(result.response.unwrap().meta.created, 1);
    assert_eq!(result.events[1], "count");
}

#[tokio::test]
async fn preparation_serial_order() {
    let result = answer(r#"{"users":[{"user_id":"c"},{"user_id":"a"},{"user_id":"b"}]}"#).await;
    assert_eq!(
        &result.events[2..6],
        ["prepare:c", "prepare:a", "prepare:b", "insert"]
    );
    assert_eq!(
        result
            .response
            .unwrap()
            .data
            .iter()
            .map(|row| row.user_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("c"), Some("a"), Some("b")]
    );
}

#[tokio::test]
async fn prepare_failure_warns_class() {
    let result =
        answer(r#"{"users":[{"user_id":"a"},{"user_id":"b"}],"failures":{"prepare":["a"]}}"#).await;
    let response = result.response.unwrap();
    assert_eq!((response.meta.created, response.meta.failed), (1, 1));
    assert_eq!(result.warnings[0].class, "RuntimeError");
    assert_eq!(result.warnings[0].index, Some(0));
    assert_eq!(result.warnings[0].stage, "prepare");
}

#[tokio::test]
async fn permission_row_survives_prepare_failure() {
    let world = World {
        input: serde_json::from_str(
            r#"{"users":[{"user_id":"a","object_permission":{}}],"prepare_extra":{"models":42}}"#,
        )
        .unwrap(),
        state: Arc::new(Mutex::new(State::default())),
        database: None,
    };
    let result = world.run().await.unwrap();
    assert_eq!(result.response.unwrap().meta.failed, 1);
    assert_eq!(world.state.lock().unwrap().permissions, ["permission-a"]);
    assert_eq!(result.warnings[0].class, "ValidationError");
    assert!(result.persisted.is_empty());
}

#[tokio::test]
async fn insert_roster_detach_publish_order() {
    let result = answer(r#"{"users":[{"user_id":"a","teams":["good","bad"],"auto_create_key":true}],"teams":[{"team_id":"good"},{"team_id":"bad"}],"failures":{"roster":["bad"]}}"#).await;
    assert_eq!(
        &result.events[4..11],
        [
            "insert",
            "roster:good",
            "roster:bad",
            "detach:a:good",
            "metric",
            "publish:a:good",
            "key:a"
        ]
    );
    assert_eq!(
        result.response.unwrap().data[0].teams.as_ref().unwrap(),
        &["good"]
    );
}

#[tokio::test]
async fn no_global_rollback() {
    let result = answer(r#"{"users":[{"user_id":"a"}],"failures":{"audit_read":[""]}}"#).await;
    assert!(result.response.is_none());
    assert_eq!(result.persisted, ["a"]);
    assert!(result.events.contains(&"insert".to_owned()));
}

#[tokio::test]
async fn followups_after_rosters() {
    let result = answer(r#"{"users":[{"user_id":"a","teams":["t"],"auto_create_key":true,"organizations":["o"]}],"teams":[{"team_id":"t"}]}"#).await;
    assert_eq!(
        &result.events[4..],
        [
            "insert",
            "roster:t",
            "metric",
            "publish:a:t",
            "key:a",
            "org:a:o:/user/bulk_new:internal_user",
            "audit-read:a",
            "audit:a:created:caller"
        ]
    );
}

#[tokio::test]
async fn key_field_allowlist() {
    let result = answer(r#"{"users":[{"user_id":"a","auto_create_key":true,"team_id":"t","agent_id":"agent","duration":"1h","key_alias":"alias","models":[],"aliases":{},"config":{},"permissions":{},"blocked":false,"spend":0,"budget_fallbacks":{},"budget_limits":[],"metadata":{},"max_parallel_requests":0,"tpm_limit":0,"rpm_limit":0,"allowed_cache_controls":[],"model_max_budget":{},"model_rpm_limit":{},"model_tpm_limit":{},"mcp_rpm_limit":{},"tag_rpm_limit":{},"guardrails":[],"policies":[],"prompts":[],"object_permission":{}}],"teams":[{"team_id":"t"}]}"#).await;
    let keys: BTreeSet<&str> = result.key_fields[0].keys().map(String::as_str).collect();
    let expected = EXPECTED_KEY_FIELDS.into_iter().collect();
    assert_eq!(keys, expected);
    assert_eq!(
        result.response.unwrap().data[0]
            .key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-a"
    );
}

#[tokio::test]
async fn key_max_budget_not_forwarded() {
    let result = answer(r#"{"users":[{"user_id":"a","auto_create_key":true,"max_budget":20,"budget_duration":"1d","team_id":null}]}"#).await;
    assert!(!result.key_fields[0].contains_key("max_budget"));
    assert!(!result.key_fields[0].contains_key("budget_duration"));
    assert!(!result.key_fields[0].contains_key("team_id"));
    assert_eq!(
        result.key_fields[0].get("request_type"),
        Some(&JsonData::String("key".to_owned()))
    );
    assert_eq!(
        result.key_fields[0].get("table_name"),
        Some(&JsonData::String("key".to_owned()))
    );
}

#[rstest]
#[case::missing("{}", None)]
#[case::number(r#"{"token":42}"#, None)]
#[case::null(r#"{"token":null}"#, None)]
#[case::extra(r#"{"token":"valid","extra":42}"#, Some("valid"))]
#[tokio::test]
async fn key_response_validation(#[case] key_response: &str, #[case] expected: Option<&str>) {
    let result = answer(&format!(
        r#"{{"users":[{{"user_id":"a","auto_create_key":true}}],"key_response":{key_response}}}"#
    ))
    .await;
    let response = result.response.unwrap();
    assert!(response.data[0].success);
    assert_eq!(
        response.data[0]
            .key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        expected
    );
    assert_eq!(response.data[0].error.is_some(), expected.is_none());
}

#[tokio::test]
async fn callback_storage_handoff() {
    let result = answer(r#"{"users":[{"user_id":"a","auto_create_key":true,"metadata":{"litellm_callback_vars":{"team":"test-value"}},"model_rpm_limit":{"m":2},"guardrails":["guard"]}]}"#).await;
    assert!(result.key_fields[0].contains_key("metadata"));
    assert_eq!(
        result.key_fields[0].get("model_rpm_limit"),
        Some(&serde_json::from_str::<JsonData>(r#"{"m":2}"#).unwrap())
    );
    assert_eq!(result.persisted, ["a"]);
}

#[tokio::test]
async fn concurrency_ten() {
    let mut input: Input = serde_json::from_str("{}").unwrap();
    input.users = (0_u8..31)
        .map(|id| {
            serde_json::from_str(&format!(r#"{{"user_id":"u{id}","auto_create_key":true}}"#))
                .unwrap()
        })
        .collect();
    let world = World {
        input,
        state: Arc::new(Mutex::new(State::default())),
        database: None,
    };
    let result = world.run().await.unwrap();
    assert_eq!(result.peak_keys, 10);
    assert_eq!(result.response.unwrap().meta.created, 31);
}

#[tokio::test]
async fn organizations_serial_stop() {
    let result = answer(r#"{"users":[{"user_id":"a","organizations":["first","first","fail","last"]},{"user_id":"b","organizations":["last"]}],"failures":{"organization":["fail"]}}"#).await;
    let orgs: Vec<&str> = result
        .events
        .iter()
        .filter(|event| event.starts_with("org:"))
        .map(String::as_str)
        .collect();
    assert_eq!(
        orgs,
        [
            "org:a:first:/user/bulk_new:internal_user",
            "org:a:first:/user/bulk_new:internal_user",
            "org:a:fail:/user/bulk_new:internal_user",
            "org:b:last:/user/bulk_new:internal_user"
        ]
    );
    assert_eq!(result.response.unwrap().meta.created, 2);
}

#[tokio::test]
async fn followup_failure_is_result() {
    let result =
        answer(r#"{"users":[{"user_id":"a","auto_create_key":true}],"failures":{"key":["a"]}}"#)
            .await;
    let response = result.response.unwrap();
    assert!(response.data[0].success);
    assert!(
        response.data[0]
            .error
            .as_ref()
            .unwrap()
            .starts_with("Failed to create key:")
    );
    assert_eq!(response.meta.created, 1);
}

#[tokio::test]
async fn audit_sorted_reread() {
    let result = answer(r#"{"users":[{"user_id":"b"},{"user_id":"a"}]}"#).await;
    assert_eq!(
        &result.events[5..],
        [
            "audit-read:a,b",
            "audit:a:created:caller",
            "audit:b:created:caller"
        ]
    );
    assert_eq!(
        result.response.unwrap().data[0].user_id.as_deref(),
        Some("b")
    );
}

#[tokio::test]
async fn audit_read_failure_after_writes() {
    let result = answer(r#"{"users":[{"user_id":"a","auto_create_key":true,"organizations":["o"]}],"failures":{"audit_read":[""]}}"#).await;
    assert!(result.response.is_none());
    assert_eq!(result.events.last().unwrap(), "audit-read:a");
    assert!(
        result
            .events
            .contains(&"org:a:o:/user/bulk_new:internal_user".to_owned())
    );
    assert_eq!(result.persisted, ["a"]);
}

#[tokio::test]
async fn audit_row_warning() {
    let result =
        answer(r#"{"users":[{"user_id":"a"},{"user_id":"b"}],"failures":{"audit":["a"]}}"#).await;
    assert_eq!(result.response.unwrap().meta.created, 2);
    assert_eq!(result.warnings[0].class, "RuntimeError");
    assert_eq!(result.warnings[0].stage, "audit");
    assert_eq!(result.events.last().unwrap(), "audit:b:created:caller");
}

#[tokio::test]
async fn success_with_followup_error() {
    let result = answer(
        r#"{"users":[{"user_id":"a","organizations":["o"]}],"failures":{"organization":["o"]}}"#,
    )
    .await;
    let response = result.response.unwrap();
    assert_eq!((response.meta.created, response.meta.failed), (1, 0));
    assert!(response.data[0].success);
    assert!(
        response.data[0]
            .error
            .as_ref()
            .unwrap()
            .starts_with("Failed to add user to organizations:")
    );
}

#[tokio::test]
async fn combined_error_order() {
    let result = answer(r#"{"users":[{"user_id":"a","teams":["t","t"],"auto_create_key":true,"organizations":["o"]}],"teams":[{"team_id":"t"}],"failures":{"roster":["t"],"key":["a"],"organization":["o"]}}"#).await;
    let response = result.response.unwrap();
    let parts: Vec<&str> = response.data[0]
        .error
        .as_ref()
        .unwrap()
        .split("; ")
        .collect();
    assert_eq!(parts.len(), 4);
    assert!(parts[0].starts_with("Failed to add user to team t:"));
    assert_eq!(parts[0], parts[1]);
    assert!(parts[2].starts_with("Failed to create key:"));
    assert!(parts[3].starts_with("Failed to add user to organizations:"));
    assert!(response.data[0].teams.as_ref().unwrap().is_empty());
}

#[tokio::test]
async fn failure_null_fields() {
    let result = answer(r#"{"users":[{"user_id":"a","budget_duration":"broken"}]}"#).await;
    let response = result.response.unwrap();
    assert!(!response.data[0].success);
    assert!(response.data[0].key.is_none());
    assert!(response.data[0].teams.is_none());
    assert!(response.data[0].error.is_some());
}

#[tokio::test]
async fn result_indexes_and_counts() {
    let result = answer(r#"{"users":[{"user_id":"a","budget_duration":"broken"},{"user_id":"b","auto_create_key":true},{"user_id":"c"}],"failures":{"key":["b"]}}"#).await;
    let response = result.response.unwrap();
    assert_eq!(
        response
            .data
            .iter()
            .map(|row| row.user_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("a"), Some("b"), Some("c")]
    );
    assert_eq!(
        (
            response.meta.total_requested,
            response.meta.created,
            response.meta.failed
        ),
        (3, 2, 1)
    );
    assert!(response.data[2].error.is_none());
}

mod postgres;

use betterlite_db::postgres_store::session::PostgresStore;

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::with_database(|pool| async move {
        let client = pool.get().await.unwrap();
        client.batch_execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_email) VALUES ('old','a@x');
            INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ('t');"#).await.unwrap();
        let conflict = World { input: serde_json::from_str(r#"{"users":[{"user_id":"old"},{"user_id":"email-conflict","user_email":"A@X"}]}"#).unwrap(), state: Arc::new(Mutex::new(State::default())), database: Some(PostgresStore { pool: Some(pool.clone()) }) };
        let conflicts = conflict.run().await.unwrap().response.unwrap();
        assert_eq!(conflicts.meta.failed, 2);
        assert_eq!(conflicts.data[0].error.as_deref(), Some("User id=old already exists"));
        assert_eq!(conflicts.data[1].error.as_deref(), Some("User email=A@X already exists"));
        let input = serde_json::from_str(r#"{"users":[{"user_id":"new","user_email":" A@X ","teams":["t"],"object_permission":{}}],"teams":[{"team_id":"t"}],"defaults":{"user_role":"custom_internal_role"}}"#).unwrap();
        let world = World { input, state: Arc::new(Mutex::new(State::default())), database: Some(PostgresStore { pool: Some(pool.clone()) }) };
        let answer = world.run().await.unwrap();
        let response = answer.response.unwrap();
        assert_eq!(response.meta.created, 1, "{response:?}");
        client.batch_execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_email,user_role,teams,models,metadata,model_max_budget)
            VALUES ('expected',' A@X ','custom_internal_role',ARRAY['t'],ARRAY[]::TEXT[],to_jsonb('{}'::TEXT),to_jsonb('{}'::TEXT));"#).await.unwrap();
        let rows = client.query(r#"SELECT user_email, user_role, teams, models, metadata::TEXT, model_max_budget::TEXT FROM "LiteLLM_UserTable" WHERE user_id IN ('new','expected') ORDER BY user_id"#, &[]).await.unwrap();
        let actual: (String,String,Vec<String>,Vec<String>,String,String) = (rows[1].get(0),rows[1].get(1),rows[1].get(2),rows[1].get(3),rows[1].get(4),rows[1].get(5));
        let expected = (rows[0].get(0),rows[0].get(1),rows[0].get(2),rows[0].get(3),rows[0].get(4),rows[0].get(5));
        assert_eq!(actual, expected);
        let member_count: i64 = client.query_one(r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE user_id='new' AND team_id='t'"#, &[]).await.unwrap().get(0);
        let permission_count: i64 = client.query_one(r#"SELECT count(*) FROM "LiteLLM_ObjectPermissionTable" p JOIN "LiteLLM_UserTable" u USING (object_permission_id) WHERE u.user_id='new'"#, &[]).await.unwrap().get(0);
        assert_eq!((member_count, permission_count), (1, 1));
        let budget: Option<String> = client.query_one(r#"SELECT budget_id FROM "LiteLLM_TeamMembership" WHERE user_id='new' AND team_id='t'"#, &[]).await.unwrap().get(0);
        assert_eq!(budget, None);
        assert_eq!(answer.events.last().unwrap(), "audit:new:created:caller");
    }).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::with_database(|pool| async move {
        let client = pool.get().await.unwrap();
        client.batch_execute(r#"INSERT INTO "LiteLLM_TeamTable" (team_id) VALUES ('bad');"#).await.unwrap();
        let invalid = World { input: serde_json::from_str(r#"{"users":[{"user_id":"invalid","object_permission":{}}],"prepare_extra":{"models":42}}"#).unwrap(), state: Arc::new(Mutex::new(State::default())), database: Some(PostgresStore { pool: Some(pool.clone()) }) };
        assert_eq!(invalid.run().await.unwrap().response.unwrap().meta.failed, 1);
        let world = World { input: serde_json::from_str(r#"{"users":[{"user_id":"landed","teams":["bad"],"auto_create_key":true}],"teams":[{"team_id":"bad"}],"failures":{"key":["landed"]}}"#).unwrap(), state: Arc::new(Mutex::new(State::default())), database: Some(PostgresStore { pool: Some(pool.clone()) }) };
        let answer = world.run().await.unwrap();
        let response = answer.response.unwrap();
        assert_eq!(response.meta.created, 1);
        assert!(response.data[0].error.as_ref().unwrap().contains("Failed to create key"));
        let counts = client.query_one(r#"SELECT (SELECT count(*) FROM "LiteLLM_UserTable"), (SELECT count(*) FROM "LiteLLM_ObjectPermissionTable"), (SELECT count(*) FROM "LiteLLM_TeamMembership")"#, &[]).await.unwrap();
        assert_eq!((counts.get::<_,i64>(0),counts.get::<_,i64>(1),counts.get::<_,i64>(2)), (1,1,0));
        let teams: Vec<String> = client.query_one(r#"SELECT teams FROM "LiteLLM_UserTable" WHERE user_id='landed'"#, &[]).await.unwrap().get(0);
        assert!(teams.is_empty());
        let roster: String = client.query_one(r#"SELECT members_with_roles::TEXT FROM "LiteLLM_TeamTable" WHERE team_id='bad'"#, &[]).await.unwrap().get(0);
        assert_eq!(roster, "[]");
    }).await;
}

mod audit;

#[tokio::test]
async fn admin_roles_are_allowed_for_proxy_admin() {
    let result = answer(r#"{"users":[{"user_id":"a","user_role":"proxy_admin"},{"user_id":"b","user_role":"proxy_admin_viewer"}]}"#).await;
    assert_eq!(result.response.unwrap().meta.created, 2);
    assert_eq!(result.persisted, ["a", "b"]);
}

#[test]
fn caller_role_defaults_only_when_absent() {
    let omitted: Input = serde_json::from_str("{}").unwrap();
    let explicit_null: Input = serde_json::from_str(r#"{"caller_role":null}"#).unwrap();
    assert_eq!(omitted.caller_role, Some(UserRole::ProxyAdmin));
    assert_eq!(explicit_null.caller_role, None);
}

#[tokio::test]
async fn teams_null_uses_defaults_and_explicit_ids_preserve_order() {
    let result = answer(r#"{"users":[{"user_id":"a","teams":null},{"user_id":"b","team_id":null,"teams":["second","first","second"]}],"defaults":{"teams":["first"]},"teams":[{"team_id":"first"},{"team_id":"second"}]}"#).await;
    let rows = result.response.unwrap().data;
    assert_eq!(rows[0].teams.as_ref().unwrap(), &["first"]);
    assert_eq!(
        rows[1].teams.as_ref().unwrap(),
        &["second", "first", "second"]
    );
}

#[tokio::test]
async fn duplicate_id_also_reserves_its_new_email() {
    let result = answer(r#"{"users":[{"user_id":"a"},{"user_id":"a","user_email":"new@x"},{"user_id":"b","user_email":"NEW@X"}]}"#).await;
    let rows = result.response.unwrap().data;
    assert_eq!(
        rows[1].error.as_deref(),
        Some("Duplicate user_id in request: a")
    );
    assert_eq!(
        rows[2].error.as_deref(),
        Some("Duplicate user_email in request: NEW@X")
    );
}

const EXPECTED_KEY_FIELDS: [&str; 29] = [
    "user_id",
    "team_id",
    "agent_id",
    "duration",
    "key_alias",
    "models",
    "aliases",
    "config",
    "permissions",
    "blocked",
    "spend",
    "budget_fallbacks",
    "budget_limits",
    "metadata",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "allowed_cache_controls",
    "model_max_budget",
    "model_rpm_limit",
    "model_tpm_limit",
    "mcp_rpm_limit",
    "tag_rpm_limit",
    "guardrails",
    "policies",
    "prompts",
    "object_permission_id",
    "request_type",
    "table_name",
];

#[tokio::test]
async fn http_detail_errors_use_the_shared_extractor() {
    let result = answer(r#"{"users":[{"user_id":"a"},{"user_id":"b","auto_create_key":true,"organizations":["o"]}],"failures":{"prepare":["a"],"key":["b"],"organization":["o"]},"http_error":{"error":"detail only","irrelevant":1}}"#).await;
    let rows = result.response.unwrap().data;
    assert_eq!(rows[0].error.as_deref(), Some("detail only"));
    assert_eq!(
        rows[1].error.as_deref(),
        Some("Failed to create key: detail only; Failed to add user to organizations: detail only")
    );
    assert_eq!(result.warnings[0].class, "HTTPException");
}

#[tokio::test]
async fn non_admin_outside_the_organization_is_denied() {
    let result = answer(r#"{"caller_role":"internal_user","users":[{"user_id":"a","teams":["t"]}],"teams":[{"team_id":"t","organization_id":"org"}]}"#).await;
    assert_eq!(result.response.unwrap().meta.failed, 1);
    assert!(result.persisted.is_empty());
}

#[tokio::test]
async fn insert_fallback_lands_and_finds_the_created_id() {
    let world = World {
        input: serde_json::from_str(r#"{"users":[{"user_id":"a"}],"failures":{"insert":[""]}}"#)
            .unwrap(),
        state: Arc::new(Mutex::new(State::default())),
        database: None,
    };
    let result = world.run().await.unwrap();
    assert_eq!(result.response.unwrap().meta.created, 1);
    assert_eq!(result.persisted, ["a"]);
    assert!(result.events.contains(&"insert-one:a".to_owned()));
    let found = world
        .find_user_ids(&["a".to_owned(), "missing".to_owned()])
        .await
        .unwrap();
    assert_eq!(found, BTreeSet::from(["a".to_owned()]));
}
