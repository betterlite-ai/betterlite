#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::Mutex;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{TokenValue, TokenWrite};
use betterlite_db::key_user_writes::retry::{
    FailureEvent, FailureFuture, FailureSink, SystemWriteClock,
};
use betterlite_db::key_user_writes::{KeyUserWrites, WritePorts};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::tool_spend::TokioPause;
use rstest::rstest;
use secrecy::SecretString;

use crate::key_patch_fields::fixtures::database::{SeedKey, TestDatabase};

#[derive(Default)]
struct Failures(Mutex<Vec<String>>);

impl FailureSink for Failures {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        self.0.lock().unwrap().push(event.error.to_string());
        Box::pin(ready(()))
    }
}

#[rstest]
#[case::policies("policies", r#"["stored-policy"]"#)]
#[case::organization("organization_id", r#""org-1""#)]
#[case::metadata("metadata", r#""{\"marker\":\"stored\"}""#)]
#[tokio::test]
async fn stored_response_preserves_fields(#[case] field: &str, #[case] expected_json: &str) {
    let database = TestDatabase::start().await;
    let connection = database.prisma().writer.session().await.unwrap();
    connection
        .batch_execute(
            r#"ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN policies TEXT[] DEFAULT '{}';
               ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN organization_id TEXT;"#,
        )
        .await
        .unwrap();
    database
        .seed_key(SeedKey {
            token: "stored-hash",
            key_alias: Some("before"),
            metadata: r#""{\"marker\":\"stored\"}""#,
            budget_id: None,
            team_id: None,
        })
        .await;
    database
        .execute(
            r#"UPDATE "LiteLLM_VerificationToken" SET policies = ARRAY['stored-policy'], organization_id = 'org-1' WHERE token = 'stored-hash'"#,
            &[],
        )
        .await;
    let failures = Failures::default();
    let jitter = SystemJitter::try_new().unwrap();
    let writer = KeyUserWrites {
        client: &connection,
        ports: WritePorts {
            clock: &SystemWriteClock,
            jitter: &jitter,
            pause: &TokioPause,
            sink: &failures,
        },
    };
    let patch = TokenWrite(BTreeMap::from([(
        TokenColumn::KeyAlias,
        TokenValue::Text(String::from("after")),
    )]));
    let outcome = writer
        .update_key(&SecretString::from("stored-hash"), &patch)
        .await;
    let stored = database.key_row("stored-hash").await;
    drop(connection);
    database.close().await;

    let response = outcome.unwrap();
    let mut returned = response.stored.unwrap().project();
    returned.remove("token");
    let expected: JsonData = serde_json::from_str(expected_json).unwrap();
    assert!(failures.0.lock().unwrap().is_empty());
    assert_eq!(stored.unwrap().get(field), Some(&expected));
    assert!(!returned.contains_key("token"));
    assert_eq!(returned.get(field), Some(&expected));
}

use super::error::UpdateError;
use super::fixtures::harness::Harness;
use super::fixtures::hooks::PythonFixture;
use super::fixtures::observed::ResponseMode;
use super::fixtures::ports::TeamMove;
use crate::key_management::error::DetailValue;
use crate::key_policy_fields::hooks::{DEFAULT_DENIAL, HookPolicyError};
use axum::http::StatusCode;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_db::key_user_writes::hash::hash_token_if_needed;
use betterlite_server_base::key_fields::decode::to_object;

const RENAME: &str = r#"{"key":"stored-hash","key_alias":"after"}"#;

#[tokio::test]
async fn validation_sequence() {
    let mut harness = Harness::new().await;
    harness.role = "internal_user";
    harness.existing = None;
    let budget = harness
        .run(r#"{"key":"missing","max_budget":-1,"permissions":{}}"#)
        .await;
    let permission = harness.run(r#"{"key":"missing","permissions":{}}"#).await;
    let missing = harness
        .run(r#"{"key":"missing","disable_global_guardrails":true}"#)
        .await;
    harness.existing = Some(serde_json::from_str("{}").unwrap());
    let guard = harness.run(r#"{"key":"stored-hash","disable_global_guardrails":true,"metadata":{"batch_enqueued_token_limit":1}}"#).await;
    let batch = harness
        .run(r#"{"key":"stored-hash","metadata":{"batch_enqueued_token_limit":1}}"#)
        .await;
    harness.database.close().await;
    assert!(matches!(budget.unwrap_err(), UpdateError::Patch(_)));
    assert!(matches!(
        permission.unwrap_err(),
        UpdateError::Delegation(_)
    ));
    assert!(matches!(missing.unwrap_err(), UpdateError::Existing(_)));
    assert!(matches!(guard.unwrap_err(), UpdateError::Guard(_)));
    assert!(matches!(batch.unwrap_err(), UpdateError::Batch(_)));
    assert!(harness.recording.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn prefetched_key_skips_read() {
    let mut harness = Harness::new().await;
    let prefetched = harness
        .run(r#"{"key":"missing","key_alias":"after"}"#)
        .await;
    harness.existing = None;
    let fetched = harness
        .run(r#"{"key":"missing","key_alias":"after"}"#)
        .await;
    let existing = harness.run(RENAME).await;
    harness.database.close().await;
    assert!(prefetched.unwrap().is_empty());
    assert!(matches!(fetched.unwrap_err(), UpdateError::Existing(_)));
    assert_eq!(
        existing.unwrap().get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
}

#[rstest]
#[case::connected(true)]
#[case::disconnected(false)]
#[tokio::test]
async fn team_permission_requires_db(#[case] present: bool) {
    let mut harness = Harness::new().await;
    harness.db_present = present;
    harness.role = "internal_user";
    harness.existing.as_mut().unwrap().team_id = Some(String::from("new"));
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    assert_eq!(
        harness
            .recording
            .calls
            .lock()
            .unwrap()
            .contains(&String::from("team-permission:")),
        present
    );
    if present {
        assert!(matches!(result.unwrap_err(), UpdateError::TeamAccess(_)));
    } else {
        assert!(matches!(result.unwrap_err(), UpdateError::Patch(_)));
    }
}

#[tokio::test]
async fn async_hook_default_accept() {
    let mut harness = Harness::new().await;
    let (python, hooks) = PythonFixture::load("accept", false).await;
    harness.hooks = hooks;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    python.close().await;
    assert_eq!(
        result.unwrap().get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
}

#[tokio::test]
async fn hook_denial_403() {
    let mut harness = Harness::new().await;
    let (python, hooks) = PythonFixture::load("deny", false).await;
    harness.hooks = hooks;
    let result = harness.run(RENAME).await;
    let stored = harness.database.key_row("stored-hash").await;
    harness.database.close().await;
    python.close().await;
    let UpdateError::Hook(error) = result.unwrap_err() else {
        panic!("hook failure");
    };
    assert_eq!(error.status_code(), Some(StatusCode::FORBIDDEN));
    assert_eq!(error.to_string(), DEFAULT_DENIAL);
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        ["team-permission:"]
    );
    assert_eq!(
        stored.unwrap().get("key_alias"),
        Some(&JsonData::String(String::from("before")))
    );
}

#[rstest]
#[case::update(false, "user_custom_key_update must be a coroutine")]
#[case::policy(true, "user_custom_key_policy must be a coroutine")]
#[tokio::test]
async fn synchronous_hook_value_error(#[case] policy: bool, #[case] expected: &str) {
    let mut harness = Harness::new().await;
    let (python, hooks) = PythonFixture::load("synchronous", policy).await;
    harness.hooks = hooks;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    python.close().await;
    assert!(matches!(
        result.unwrap_err(),
        UpdateError::Hook(HookPolicyError::NotCoroutine {
            message
        }) if message == expected
    ));
}

#[tokio::test]
async fn upperbounds_do_not_fill_defaults() {
    let mut harness = Harness::new().await;
    harness.upperbound = Some(serde_json::from_str(r#"{"max_budget":10,"rpm_limit":5}"#).unwrap());
    let omitted = harness.run(RENAME).await;
    let over = harness
        .run(r#"{"key":"stored-hash","max_budget":11}"#)
        .await;
    let equal = harness
        .run(r#"{"key":"stored-hash","max_budget":10}"#)
        .await;
    harness.database.close().await;
    assert_eq!(omitted.unwrap().get("max_budget"), Some(&JsonData::Null));
    assert!(matches!(over.unwrap_err(), UpdateError::Limit(_)));
    assert_eq!(
        equal.unwrap().get("max_budget"),
        Some(&serde_json::from_str::<JsonData>("10").unwrap())
    );
}

#[tokio::test]
async fn team_lookup_db_only() {
    let harness = Harness::new().await;
    harness
        .cache
        .async_set(
            Some("team_id:new"),
            &serde_json::from_str::<JsonData>(r#"{"team_id":"stale","tpm_limit":0}"#).unwrap(),
            WriteOptions::default(),
        )
        .await
        .unwrap();
    let result = harness.run(r#"{"key":"stored-hash","team_id":"new","tpm_limit":11,"tpm_limit_type":"guaranteed_throughput"}"#).await;
    harness.database.close().await;
    assert!(matches!(result.unwrap_err(), UpdateError::Limit(_)));
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        [
            "team-permission:",
            "team:new",
            "team-db:new:true",
            "team-limits:",
            "limit-read:new"
        ]
    );
}

#[tokio::test]
async fn changed_team_no_router_400() {
    let mut harness = Harness::new().await;
    harness.router = false;
    harness.missing_team = true;
    let result = harness
        .run(r#"{"key":"stored-hash","team_id":"new"}"#)
        .await;
    harness.database.close().await;
    assert!(
        matches!(result.unwrap_err(), UpdateError::Http { status: 400, detail: DetailValue::Error(message) } if message == "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI.")
    );
}

#[tokio::test]
async fn changed_team_missing_500() {
    let mut harness = Harness::new().await;
    harness.missing_team = true;
    let result = harness
        .run(r#"{"key":"stored-hash","team_id":"new"}"#)
        .await;
    harness.database.close().await;
    assert!(
        matches!(result.unwrap_err(), UpdateError::Http { status: 500, detail: DetailValue::Error(message) } if message == "Team object not found for team change validation")
    );
}

#[rstest]
#[case::rates(r#"{"token":"stored-hash","tpm_limit":11}"#, true)]
#[case::owner(r#"{"token":"stored-hash","user_id":"outsider"}"#, true)]
#[case::models(r#"{"token":"stored-hash","models":["forbidden"]}"#, true)]
#[case::allowed(
    r#"{"token":"stored-hash","models":["allowed"],"tpm_limit":10}"#,
    false
)]
#[tokio::test]
async fn old_key_limits_checked(#[case] old: &str, #[case] denied: bool) {
    let mut harness = Harness::new().await;
    harness.existing = Some(serde_json::from_str(old).unwrap());
    harness.team =
        serde_json::from_str(r#"{"team_id":"new","models":["allowed"],"tpm_limit":10}"#).unwrap();
    let result = harness.run(r#"{"key":"stored-hash","team_id":"new","tpm_limit":1,"models":["allowed"],"user_id":null}"#).await;
    harness.database.close().await;
    assert_eq!(
        harness.recording.team_moves.lock().unwrap().as_slice(),
        [TeamMove {
            key: to_object(harness.existing.as_ref().unwrap()).unwrap(),
            destination: String::from("new"),
            caller: Some(String::from("actor")),
            allowed: !denied,
        }]
    );
    if denied {
        assert!(matches!(result.unwrap_err(), UpdateError::Existing(_)));
    } else {
        assert_eq!(
            result.unwrap().get("team_id"),
            Some(&JsonData::String(String::from("new")))
        );
    }
}

#[tokio::test]
async fn effective_policy_before_write() {
    let mut harness = Harness::new().await;
    let (python, hooks) = PythonFixture::load("policy", true).await;
    harness.hooks = hooks;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    python.close().await;
    assert!(
        matches!(result.unwrap_err(), UpdateError::Hook(HookPolicyError::Denied { message }) if message == "update|before|after|after")
    );
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        ["team-permission:", "prepare:"]
    );
}

#[tokio::test]
async fn no_db_before_write_500() {
    let mut harness = Harness::new().await;
    harness.db_present = false;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    let UpdateError::Patch(error) = result.unwrap_err() else {
        panic!("missing db");
    };
    assert_eq!(error.to_string(), "Database not connected");
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        ["prepare:"]
    );
}

#[tokio::test]
async fn permission_write_survives_key_failure() {
    let harness = Harness::new().await;
    let result = harness.run(r#"{"key":"stored-hash","key_alias":"rejected","object_permission":{"models":["permitted"]}}"#).await;
    let count = harness.database.permission_count().await;
    let stored = harness.database.key_row("stored-hash").await;
    harness.database.close().await;
    assert!(matches!(result.unwrap_err(), UpdateError::Write(_)));
    assert_eq!(count, 1);
    assert_eq!(
        stored.unwrap().get("key_alias"),
        Some(&JsonData::String(String::from("before")))
    );
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        ["team-permission:", "prepare:", "write:stored-hash"]
    );
    assert_eq!(harness.recording.retries.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn prepared_callback_vars_encrypted() {
    let harness = Harness::new().await;
    let result = harness.run(r#"{"key":"stored-hash","metadata":{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_secret":"plaintext"}}]}}"#).await;
    harness.database.close().await;
    let returned = result.unwrap();
    let Some(JsonData::Object(metadata)) = returned.get("metadata") else {
        panic!("stored metadata object");
    };
    let Some(JsonData::Array(logging)) = metadata.get("logging") else {
        panic!("logging array");
    };
    let Some(JsonData::Object(entry)) = logging.first() else {
        panic!("logging entry");
    };
    let Some(JsonData::Object(callback_vars)) = entry.get("callback_vars") else {
        panic!("callback vars");
    };
    let Some(JsonData::String(secret)) = callback_vars.get("langfuse_secret") else {
        panic!("encrypted secret string");
    };
    assert!(secret.starts_with("litellm_enc::"));
    assert!(!secret.contains("plaintext"));
}

#[rstest]
#[case::raw("sk-b1220")]
#[case::hash("stored-hash")]
#[tokio::test]
async fn hashed_token_update(#[case] key: &str) {
    let harness = Harness::new().await;
    let hashed = hash_token_if_needed(key);
    harness
        .database
        .execute(
            r#"UPDATE "LiteLLM_VerificationToken" SET token = $1"#,
            &[&hashed],
        )
        .await;
    let result = harness
        .run(&format!(r#"{{"key":"{key}","access_group_ids":["g1"]}}"#))
        .await;
    let stored = harness.database.key_row(&hashed).await;
    harness.database.close().await;
    assert!(!result.unwrap().contains_key("token"));
    assert!(stored.is_some());
    let calls = harness.recording.calls.lock().unwrap();
    assert!(calls.contains(&format!("key:{hashed}")));
    assert!(calls.contains(&format!("sync:{hashed}")));
    drop(calls);
}

#[tokio::test]
async fn permission_then_key_eviction() {
    let mut harness = Harness::new().await;
    harness.database.seed_permission("old").await;
    harness.existing.as_mut().unwrap().object_permission_id = Some(String::from("old"));
    harness
        .cache
        .async_set(
            Some("object_permission_id:old"),
            &"stale",
            WriteOptions::default(),
        )
        .await
        .unwrap();
    harness
        .cache
        .async_set(Some("stored-hash"), &"stale", WriteOptions::default())
        .await
        .unwrap();
    let result = harness
        .run(r#"{"key":"stored-hash","object_permission":{"models":["new"]}}"#)
        .await;
    let permission = harness
        .cache
        .async_get_typed::<String>("object_permission_id:old", false)
        .await;
    let key = harness
        .cache
        .async_get_typed::<String>("stored-hash", false)
        .await;
    harness.database.close().await;
    result.unwrap();
    assert_eq!(permission.unwrap(), None);
    assert_eq!(key.unwrap(), None);
    let calls = harness.recording.calls.lock().unwrap();
    assert_eq!(
        calls.get(3).map(String::as_str),
        Some("permissions:[Some(\"old\"), Some(\"old\")]")
    );
    assert_eq!(calls.get(4).map(String::as_str), Some("key:stored-hash"));
}

#[tokio::test]
async fn sync_after_eviction() {
    let harness = Harness::new().await;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    result.unwrap();
    assert_eq!(
        harness.recording.calls.lock().unwrap().as_slice(),
        [
            "team-permission:",
            "prepare:",
            "write:stored-hash",
            "permissions:[None, None]",
            "key:stored-hash",
            "publish:stored-hash",
            "sync:stored-hash",
            "hook:scheduled"
        ]
    );
}

#[tokio::test]
async fn sync_failure_keeps_writes() {
    let harness = Harness::new().await;
    harness
        .database
        .execute(r#"DROP TABLE "LiteLLM_AccessGroupTable""#, &[])
        .await;
    let result = harness
        .run(r#"{"key":"stored-hash","key_alias":"after","access_group_ids":["g1"]}"#)
        .await;
    let stored = harness.database.key_row("stored-hash").await;
    harness.database.close().await;
    assert!(matches!(result.unwrap_err(), UpdateError::Sync(_)));
    assert_eq!(
        stored.unwrap().get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
    assert_eq!(
        harness
            .recording
            .calls
            .lock()
            .unwrap()
            .last()
            .map(String::as_str),
        Some("sync:stored-hash")
    );
    assert!(harness.recording.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn hook_scheduled_before_null_response_error() {
    let mut harness = Harness::new().await;
    harness.mode = ResponseMode::Null;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "Failed to update key got response = None"
    );
    let events = harness.recording.events.lock().unwrap();
    let (event, caller, changed_by) = events.first().unwrap();
    assert_eq!(event.response, JsonData::Null);
    assert_eq!(event.row.key_alias.as_deref(), Some("before"));
    assert_eq!(caller.identity.user_id.as_deref(), Some("actor"));
    assert_eq!(changed_by.as_deref(), Some("operator"));
    drop(events);
}

#[tokio::test]
async fn response_dump_and_token_removed() {
    let harness = Harness::new().await;
    harness.database.execute(r#"UPDATE "LiteLLM_VerificationToken" SET policies = ARRAY['policy'], organization_id = 'org'"#, &[]).await;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    let returned = result.unwrap();
    assert!(!returned.contains_key("token"));
    assert_eq!(
        returned.get("policies"),
        Some(&serde_json::from_str::<JsonData>(r#"["policy"]"#).unwrap())
    );
    assert_eq!(
        returned.get("organization_id"),
        Some(&JsonData::String(String::from("org")))
    );
    assert!(!returned.contains_key("org_id"));
}

#[tokio::test]
async fn absent_data_empty() {
    let mut harness = Harness::new().await;
    harness.mode = ResponseMode::AbsentData;
    let result = harness.run(RENAME).await;
    harness.database.close().await;
    assert!(result.unwrap().is_empty());
    assert_eq!(harness.recording.events.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn no_spend_counter_write() {
    let harness = Harness::new().await;
    let result = harness.run(r#"{"key":"stored-hash","spend":2.25}"#).await;
    let stored = harness.database.key_row("stored-hash").await;
    harness.database.close().await;
    assert!(harness.recording.spend_writes.lock().unwrap().is_empty());
    assert_eq!(
        result.unwrap().get("spend"),
        Some(&serde_json::from_str::<JsonData>("2.25").unwrap())
    );
    assert_eq!(
        stored.unwrap().get("spend"),
        Some(&serde_json::from_str::<JsonData>("2.25").unwrap())
    );
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let harness = Harness::new().await;
    let result = harness.run(r#"{"key":"stored-hash","key_alias":"after","access_group_ids":["g1"],"object_permission":{"models":["allowed"]}}"#).await;
    let connection = harness.database.prisma().writer.session().await.unwrap();
    let groups: Vec<String> = connection.query_one(r#"SELECT assigned_key_ids FROM "LiteLLM_AccessGroupTable" WHERE access_group_id = 'g1'"#, &[]).await.unwrap().get(0);
    let stored = harness.database.key_row("stored-hash").await;
    let permissions = harness.database.permission_count().await;
    drop(connection);
    harness.database.close().await;
    let returned = result.unwrap();
    assert_eq!(groups, ["stored-hash"]);
    assert_eq!(permissions, 1);
    assert!(matches!(
        returned.get("object_permission"),
        Some(JsonData::Object(_))
    ));
    let row = stored.unwrap();
    assert_eq!(
        row.get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
    assert!(matches!(row.get("updated_at"), Some(JsonData::String(_))));
    assert!(matches!(
        row.get("settings_updated_at"),
        Some(JsonData::String(_))
    ));
}

#[tokio::test]
async fn postgres_failure_effects() {
    let harness = Harness::new().await;
    harness
        .database
        .execute(r#"DROP TABLE "LiteLLM_AccessGroupTable""#, &[])
        .await;
    let result = harness.run(r#"{"key":"stored-hash","key_alias":"after","object_permission":{"models":["allowed"]},"access_group_ids":["g1"]}"#).await;
    let stored = harness.database.key_row("stored-hash").await;
    let permissions = harness.database.permission_count().await;
    harness.database.close().await;
    assert!(matches!(result.unwrap_err(), UpdateError::Sync(_)));
    assert_eq!(permissions, 1);
    let row = stored.unwrap();
    assert_eq!(
        row.get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
    assert!(matches!(
        row.get("object_permission_id"),
        Some(JsonData::String(_))
    ));
    assert!(
        harness
            .recording
            .calls
            .lock()
            .unwrap()
            .contains(&String::from("publish:stored-hash"))
    );
    assert!(harness.recording.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permission_registry_rejects_ambiguous_names() {
    let mut harness = Harness::new().await;
    harness.servers = serde_json::from_str(r#"[{"server_id":"one","name":"shared","transport":"sse","url":"https://one.invalid"},{"server_id":"two","name":"shared","transport":"sse","url":"https://two.invalid"}]"#).unwrap();
    let result = harness.run(r#"{"key":"stored-hash","object_permission":{"mcp_tool_permissions":{"shared":["search"]}}}"#).await;
    let count = harness.database.permission_count().await;
    harness.database.close().await;
    assert!(
        matches!(result.unwrap_err(), UpdateError::Patch(error) if error.to_string().contains("Ambiguous"))
    );
    assert_eq!(count, 0);
}

#[rstest]
#[case::absent(r#"{"key":"stored-hash"}"#, true)]
#[case::null(r#"{"key":"stored-hash","access_group_ids":null}"#, false)]
#[case::empty(r#"{"key":"stored-hash","access_group_ids":[]}"#, false)]
#[tokio::test]
async fn group_presence_controls_detach(#[case] request: &str, #[case] retained: bool) {
    let mut harness = Harness::new().await;
    harness.existing.as_mut().unwrap().access_group_ids = Some(vec![String::from("g1")]);
    harness.database.execute(r#"UPDATE "LiteLLM_AccessGroupTable" SET assigned_key_ids = ARRAY['stored-hash'] WHERE access_group_id = 'g1'"#, &[]).await;
    let result = harness.run(request).await;
    let connection = harness.database.prisma().writer.session().await.unwrap();
    let groups: Vec<String> = connection.query_one(r#"SELECT assigned_key_ids FROM "LiteLLM_AccessGroupTable" WHERE access_group_id = 'g1'"#, &[]).await.unwrap().get(0);
    drop(connection);
    harness.database.close().await;
    result.unwrap();
    assert_eq!(groups.contains(&String::from("stored-hash")), retained);
}
