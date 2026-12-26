#![cfg(test)]

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::error::BulkError;
use crate::proxy_request_contracts::ContractError;
use fixtures::{Harness, Mode};

mod fixtures;

#[tokio::test]
async fn database_first() {
    let mut harness = Harness::new(0);
    harness.backend.connected = false;
    harness.caller.user_role = None;
    let failure = harness
        .run(r#"{"all_users":true,"user_updates":{"user_role":"proxy_admin"}}"#)
        .await
        .unwrap_err();
    assert_eq!(failure.status(), 500);
    assert!(failure.to_string().contains("Database"));
    assert!(harness.backend.events().is_empty());
}

#[rstest]
#[case::list(r#"{"users":[{"user_id":"self"},{"user_id":"other","user_role":"internal_user"}]}"#)]
#[case::patch(r#"{"all_users":true,"user_updates":{"user_role":"internal_user"}}"#)]
#[tokio::test]
async fn role_guard_whole_batch(#[case] input: &str) {
    let mut harness = Harness::new(1);
    harness.caller.user_role = Some(UserRole::ProxyAdminViewer);
    assert_eq!(harness.run(input).await.unwrap_err().status(), 403);
    assert!(harness.backend.events().is_empty());
}

#[tokio::test]
async fn selection_omitted_vs_null() {
    let harness = Harness::new(1);
    assert_eq!(harness.run("{}").await.unwrap_err().status(), 400);
    let error = Harness::decode(r#"{"user_updates":null}"#).unwrap_err();
    assert!(matches!(error, ContractError::Validation { .. }));
}

#[tokio::test]
async fn conflicting_selectors_422() {
    let error =
        Harness::decode(r#"{"users":[{"user_id":"a"}],"all_users":true,"user_updates":{}}"#)
            .unwrap_err();
    assert!(matches!(error, ContractError::Validation { .. }));
    let harness = Harness::new(1);
    let response = harness
        .run(r#"{"users":[{"user_id":"a"}],"all_users":true}"#)
        .await
        .unwrap();
    assert_eq!(response.successful_updates, 1);
}

#[tokio::test]
async fn all_users_admin_only() {
    let mut harness = Harness::new(1);
    harness.caller.user_role = Some(UserRole::InternalUser);
    assert_eq!(
        harness
            .run(r#"{"all_users":true,"user_updates":{}}"#)
            .await
            .unwrap_err()
            .status(),
        403
    );
    assert!(harness.backend.events().is_empty());
}

#[rstest]
#[case::empty(0, 400)]
#[case::boundary(500, 200)]
#[case::oversized(501, 400)]
#[tokio::test]
async fn all_users_limit_after_read(#[case] count: usize, #[case] status: u16) {
    let harness = Harness::new(count);
    let result = harness.run(r#"{"all_users":true,"user_updates":{}}"#).await;
    assert_eq!(result.map_or_else(|error| error.status(), |_| 200), status);
    assert_eq!(harness.backend.events().first().unwrap(), "snapshot");
}

#[tokio::test]
async fn all_users_password_null_vs_empty() {
    let harness = Harness::new(1);
    assert_eq!(
        harness
            .run(r#"{"all_users":true,"user_updates":{"password":""}}"#)
            .await
            .unwrap_err()
            .status(),
        400
    );
    assert!(harness.backend.events().is_empty());
    assert_eq!(
        harness
            .run(r#"{"all_users":true,"user_updates":{"password":null}}"#)
            .await
            .unwrap()
            .successful_updates,
        1
    );
}

#[tokio::test]
async fn duplicate_updates_repeat() {
    let harness = Harness::new(0);
    let response = harness
        .run(r#"{"users":[{"user_id":"a"},{"user_id":"a"}]}"#)
        .await
        .unwrap();
    assert_eq!(
        (
            response.total_requested,
            response.successful_updates,
            response.failed_updates
        ),
        (2, 2, 0)
    );
    assert_eq!(
        harness.backend.events(),
        ["preflight:0", "single:a", "single:a"]
    );
}

#[tokio::test]
async fn fast_result_is_patch() {
    let harness = Harness::new(2);
    let response = harness
        .run(r#"{"all_users":true,"user_updates":{"user_alias":"new"}}"#)
        .await
        .unwrap();
    let first = response.results.first().unwrap();
    assert_eq!(first.user_id.as_deref(), Some("user-0"));
    assert_eq!(first.user_email.as_deref(), Some("user-0@example.com"));
    assert_eq!(first.updated_user.as_ref().unwrap().0.len(), 2);
    assert_eq!(first.error, None);
    assert_eq!(harness.backend.events(), ["snapshot", "write", "audit"]);
}

#[rstest]
#[case::max(r#"{"max_budget":null}"#, true)]
#[case::model(r#"{"model_max_budget":{}}"#, true)]
#[case::spend(r#"{"spend":2}"#, false)]
#[case::metadata(r#"{"metadata":{"x":1}}"#, false)]
#[tokio::test]
async fn fast_invalidation_field_set(#[case] patch: &str, #[case] invalidates: bool) {
    let harness = Harness::new(1);
    harness
        .run(&format!("{{\"all_users\":true,\"user_updates\":{patch}}}"))
        .await
        .unwrap();
    assert_eq!(
        harness
            .backend
            .events()
            .contains(&String::from("evict:user-0")),
        invalidates
    );
}

#[tokio::test]
async fn fast_metadata_payload_unchanged() {
    let harness = Harness::new(1);
    harness.run(r#"{"all_users":true,"user_updates":{"metadata":{"logging":[{"callback_vars":{"api_key":"raw"}}]},"model_max_budget":{"m":2}}}"#).await.unwrap();
    let patch = harness.backend.patch.lock().unwrap();
    assert!(matches!(patch.get("metadata"), Some(JsonData::Object(_))));
    assert_eq!(
        patch.get("model_max_budget"),
        Some(&JsonData::String(String::from("{\"m\":2}")))
    );
}

#[rstest]
#[case::write(Mode::WriteFailure, vec!["snapshot", "write", "preflight:0", "single:user-0"])]
#[case::cache(Mode::CacheFailure, vec!["snapshot", "write", "evict:user-0", "evict:user-1", "preflight:0", "single:user-0"])]
#[tokio::test]
async fn cache_failure_rewrite_then_500(#[case] mode: Mode, #[case] events: Vec<&str>) {
    let mut harness = Harness::new(2);
    harness.backend.mode = mode;
    let failure = harness
        .run(r#"{"all_users":true,"user_updates":{"max_budget":1}}"#)
        .await
        .unwrap_err();
    assert!(matches!(failure, BulkError::MissingEmail));
    assert_eq!(harness.backend.events(), events);
}

#[tokio::test]
async fn partial_fast_result_count() {
    let mut harness = Harness::new(3);
    harness.backend.mode = Mode::ResultFailure;
    let response = harness
        .run(r#"{"all_users":true,"user_updates":{}}"#)
        .await
        .unwrap();
    assert_eq!(
        (
            response.total_requested,
            response.successful_updates,
            response.failed_updates
        ),
        (3, 1, 0)
    );
    assert_eq!(response.results.len(), 1);
    assert_eq!(harness.backend.events(), ["snapshot", "write"]);
}

#[tokio::test]
async fn password_preflight_before_writes() {
    let harness = Harness::new(0);
    harness
        .run(r#"{"users":[{"user_id":"a","password":"one"},{"user_id":"b","password":"two"}]}"#)
        .await
        .unwrap();
    assert_eq!(
        harness.backend.events(),
        ["preflight:2", "single:a", "single:b"]
    );
}

#[tokio::test]
async fn all_users_empty() {
    let harness = Harness::new(0);
    let error = harness
        .run(r#"{"all_users":true,"user_updates":{}}"#)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "No users found to update");
    assert_eq!(harness.backend.events(), ["snapshot"]);
}

#[rstest]
#[case::at_limit(500, true)]
#[case::over_limit(501, false)]
#[tokio::test]
async fn individual_limit_500(#[case] count: usize, #[case] accepted: bool) {
    let harness = Harness::new(0);
    let users = vec![r#"{"user_id":"a"}"#; count].join(",");
    let outcome = harness.run(&format!("{{\"users\":[{users}]}}")).await;
    if accepted {
        assert_eq!(outcome.unwrap().total_requested, 500);
    } else {
        assert_eq!(outcome.unwrap_err().status(), 400);
        assert!(harness.backend.events().is_empty());
    }
}

#[tokio::test]
async fn changed_by_forwarding() {
    let mut harness = Harness::new(1);
    harness.changed_by = Some(String::from("delegated"));
    harness
        .run(r#"{"all_users":true,"user_updates":{}}"#)
        .await
        .unwrap();
    harness
        .run(r#"{"users":[{"user_id":"target"}]}"#)
        .await
        .unwrap();
    let audits = harness.backend.audits.lock().unwrap();
    assert_eq!(
        audits.first().unwrap().changed_by.as_deref(),
        Some("delegated")
    );
    assert_eq!(
        *harness.backend.attributions.lock().unwrap(),
        vec![Some(String::from("delegated"))]
    );
}

#[tokio::test]
async fn single_bulk_audit() {
    let harness = Harness::new(3);
    harness
        .run(r#"{"all_users":true,"user_updates":{"user_alias":"x"}}"#)
        .await
        .unwrap();
    let audits = harness.backend.audits.lock().unwrap();
    assert_eq!(audits.len(), 1);
    let audit = audits.first().unwrap();
    let user_id = audit.user_id.clone();
    let changed_by = audit.changed_by.clone();
    let before_value = audit.before_value.clone();
    let after_value = audit.after_value.clone();
    drop(audits);
    assert_eq!(user_id, "admin");
    assert_eq!(changed_by.as_deref(), Some("admin"));
    assert_eq!(before_value.as_deref(), Some("Updated 3 users"));
    assert_eq!(after_value, r#"{"user_alias":"x"}"#);
}

#[tokio::test]
async fn audit_json_datetime_warning() {
    let mut harness = Harness::new(1);
    harness
        .run(r#"{"all_users":true,"user_updates":{"budget_duration":"1d"}}"#)
        .await
        .unwrap();
    assert!(harness.backend.audits.lock().unwrap().is_empty());
    assert_eq!(harness.backend.events(), ["snapshot", "write"]);
    harness.backend.mode = Mode::AuditFailure;
    assert_eq!(
        harness
            .run(r#"{"all_users":true,"user_updates":{}}"#)
            .await
            .unwrap()
            .successful_updates,
        1
    );
}

#[tokio::test]
async fn password_verdict_skips_row() {
    let mut harness = Harness::new(0);
    harness.backend.mode = Mode::RejectPassword;
    let result = harness
        .run(r#"{"users":[{"user_id":"bad","password":"weak"},{"user_id":"ok"}]}"#)
        .await
        .unwrap();
    assert_eq!((result.successful_updates, result.failed_updates), (1, 1));
    assert_eq!(harness.backend.events(), ["preflight:1", "single:ok"]);
    assert_eq!(
        result.results.first().unwrap().error.as_deref(),
        Some(
            "This password appears in known data breaches and cannot be used. Please choose a different password."
        )
    );
}

#[tokio::test]
async fn password_hash_not_revalidated() {
    let harness = Harness::new(0);
    harness
        .run(r#"{"users":[{"user_id":"a","password":"valid"}]}"#)
        .await
        .unwrap();
    assert_eq!(harness.backend.events(), ["preflight:1", "single:a"]);
}

#[tokio::test]
async fn individual_serial_order() {
    let harness = Harness::new(0);
    harness
        .run(r#"{"users":[{"user_id":"first"},{"user_id":"second"},{"user_id":"first"}]}"#)
        .await
        .unwrap();
    assert_eq!(
        harness.backend.events(),
        [
            "preflight:0",
            "single:first",
            "single:second",
            "single:first"
        ]
    );
}

#[tokio::test]
async fn response_id_and_requested_email() {
    let harness = Harness::new(0);
    let result = harness
        .run(r#"{"users":[{"user_id":"requested","user_email":"request@example.com"}]}"#)
        .await
        .unwrap();
    let row = result.results.first().unwrap();
    assert_eq!(row.user_id.as_deref(), Some("resolved-requested"));
    assert_eq!(row.user_email.as_deref(), Some("request@example.com"));
    assert_eq!(row.updated_user.as_ref().unwrap().0.len(), 2);
}

#[tokio::test]
async fn bare_model_insert_row_failure() {
    let mut harness = Harness::new(0);
    harness.backend.mode = Mode::BareModel;
    let result = harness
        .run(r#"{"users":[{"user_email":"new@example.com"}]}"#)
        .await
        .unwrap();
    assert_eq!((result.successful_updates, result.failed_updates), (0, 1));
    assert_eq!(result.results.first().unwrap().user_id, None);
    assert_eq!(harness.backend.events(), ["preflight:0", "single:by-email"]);
}

#[tokio::test]
async fn row_error_text_and_continue() {
    let mut harness = Harness::new(0);
    harness.backend.mode = Mode::RowFailure;
    let result = harness
        .run(r#"{"users":[{"user_id":"bad"},{"user_id":"good"}]}"#)
        .await
        .unwrap();
    assert_eq!(
        result.results.first().unwrap().error.as_deref(),
        Some("403: denied")
    );
    assert!(result.results.last().unwrap().success);
}

#[tokio::test]
async fn mixed_counts_and_order() {
    let mut harness = Harness::new(0);
    harness.backend.mode = Mode::RowFailure;
    let result = harness
        .run(r#"{"users":[{"user_id":"good"},{"user_id":"bad"},{"user_id":"good"}]}"#)
        .await
        .unwrap();
    assert_eq!(
        (
            result.total_requested,
            result.successful_updates,
            result.failed_updates
        ),
        (3, 2, 1)
    );
    let ids: Vec<_> = result
        .results
        .iter()
        .map(|row| row.user_id.as_deref().unwrap())
        .collect();
    assert_eq!(ids, ["resolved-good", "bad", "resolved-good"]);
}

#[tokio::test]
async fn preflight_unexpected_500() {
    let mut harness = Harness::new(0);
    harness.backend.mode = Mode::PreflightFailure;
    assert_eq!(
        harness
            .run(r#"{"users":[{"user_id":"a"}]}"#)
            .await
            .unwrap_err()
            .status(),
        500
    );
    assert_eq!(harness.backend.events(), ["preflight:0"]);
}

#[tokio::test]
async fn fast_write_failure_fallback_500() {
    let mut harness = Harness::new(3);
    harness.backend.mode = Mode::WriteFailure;
    assert!(matches!(
        harness
            .run(r#"{"all_users":true,"user_updates":{}}"#)
            .await
            .unwrap_err(),
        BulkError::MissingEmail
    ));
    assert_eq!(
        harness.backend.events(),
        ["snapshot", "write", "preflight:0", "single:user-0"]
    );
}

#[tokio::test]
async fn invalidate_chunks_fifty() {
    use std::sync::atomic::Ordering;
    let harness = Harness::new(101);
    harness
        .run(r#"{"all_users":true,"user_updates":{"max_budget":1}}"#)
        .await
        .unwrap();
    assert_eq!(harness.backend.maximum.load(Ordering::SeqCst), 50);
    let events = harness.backend.events();
    let evictions: Vec<_> = events
        .iter()
        .filter(|event| event.starts_with("evict:"))
        .collect();
    assert_eq!(evictions.len(), 101);
    assert_eq!(evictions.first().unwrap().as_str(), "evict:user-0");
    assert_eq!(evictions.last().unwrap().as_str(), "evict:user-100");
}

#[tokio::test]
async fn model_budget_json_only() {
    let harness = Harness::new(1);
    let response = harness
        .run(r#"{"all_users":true,"user_updates":{"model_max_budget":{"m":2},"metadata":{"x":1}}}"#)
        .await
        .unwrap();
    assert!(matches!(
        harness
            .backend
            .patch
            .lock()
            .unwrap()
            .get("model_max_budget"),
        Some(JsonData::String(_))
    ));
    assert!(matches!(
        response
            .results
            .first()
            .unwrap()
            .updated_user
            .as_ref()
            .unwrap()
            .0
            .get("model_max_budget"),
        Some(JsonData::Object(_))
    ));
}

#[tokio::test]
async fn fast_permission_payload() {
    let harness = Harness::new(1);
    harness
        .run(
            r#"{"all_users":true,"user_updates":{"object_permission":{"mcp_servers":["server"]}}}"#,
        )
        .await
        .unwrap();
    assert!(matches!(
        harness
            .backend
            .patch
            .lock()
            .unwrap()
            .get("object_permission"),
        Some(JsonData::Object(_))
    ));
    assert_eq!(harness.backend.events(), ["snapshot", "write", "audit"]);
}

#[tokio::test]
async fn fast_spend_counter_unchanged() {
    let harness = Harness::new(1);
    harness
        .run(r#"{"all_users":true,"user_updates":{"spend":2}}"#)
        .await
        .unwrap();
    assert_eq!(harness.backend.events(), ["snapshot", "write", "audit"]);
}

#[tokio::test]
async fn postgres_fast_path() {
    let (_fixture, store) = fixtures::postgres::database().await;
    let session = store.session().await.unwrap();
    session.execute(r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "created_at") VALUES ('older', '2025-01-01'), ('newer', '2025-02-01')"#, &[]).await.unwrap();
    let mut harness = Harness::new(0);
    harness.backend.database = Some(store);
    harness.backend.mode = Mode::ConcurrentInsert;
    let response = harness
        .run(
            r#"{"all_users":true,"user_updates":{"user_alias":"bulk","model_max_budget":{"m":2}}}"#,
        )
        .await
        .unwrap();
    assert_eq!(response.total_requested, 2);
    assert_eq!(
        response.results.first().unwrap().user_id.as_deref(),
        Some("newer")
    );
    let rows = session
        .query(
            r#"SELECT "user_alias", "model_max_budget"::text FROM "LiteLLM_UserTable""#,
            &[],
        )
        .await
        .unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                serde_json::from_str::<JsonData>(&row.get::<_, String>(1)).unwrap(),
            )
        })
        .collect();
    let expected_budget = serde_json::from_str::<JsonData>(r#"{"m":2}"#).unwrap();
    assert_eq!(actual, vec![(String::from("bulk"), expected_budget); 3]);
}

#[tokio::test]
async fn postgres_fallback_effects() {
    let (_fixture, store) = fixtures::postgres::database().await;
    let session = store.session().await.unwrap();
    session.batch_execute(r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "created_at") VALUES ('first', '2025-02-01'), ('second', '2025-01-01'); CREATE TABLE writes (user_id text); CREATE FUNCTION record_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO writes VALUES (NEW.user_id); RETURN NEW; END $$; CREATE TRIGGER count_writes AFTER UPDATE ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION record_write();"#).await.unwrap();
    let mut harness = Harness::new(0);
    harness.backend.database = Some(store);
    harness.backend.mode = Mode::CacheFailure;
    assert!(matches!(
        harness
            .run(r#"{"all_users":true,"user_updates":{"max_budget":2,"user_alias":"bulk"}}"#)
            .await
            .unwrap_err(),
        BulkError::MissingEmail
    ));
    let counts = session
        .query(
            "SELECT user_id, count(*) FROM writes GROUP BY user_id ORDER BY user_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(counts.len(), 2);
    assert_eq!(counts.first().unwrap().get::<_, i64>(1), 2);
    assert_eq!(counts.last().unwrap().get::<_, i64>(1), 1);
}

#[tokio::test]
async fn fast_update_all_rows() {
    let harness = Harness::new(2);
    let response = harness
        .run(r#"{"all_users":true,"user_updates":{"user_alias":"all"}}"#)
        .await
        .unwrap();
    assert_eq!(response.successful_updates, 2);
    assert_eq!(harness.backend.events(), ["snapshot", "write", "audit"]);
}

#[tokio::test]
async fn concurrent_insert_response_snapshot() {
    let (_fixture, store) = fixtures::postgres::database().await;
    let session = store.session().await.unwrap();
    session
        .execute(
            r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('before')"#,
            &[],
        )
        .await
        .unwrap();
    let mut harness = Harness::new(0);
    harness.backend.database = Some(store);
    harness.backend.mode = Mode::ConcurrentInsert;
    let response = harness
        .run(r#"{"all_users":true,"user_updates":{"user_alias":"after"}}"#)
        .await
        .unwrap();
    assert_eq!(response.total_requested, 1);
    assert_eq!(
        response.results.first().unwrap().user_id.as_deref(),
        Some("before")
    );
    assert_eq!(
        session
            .query_one(
                r#"SELECT "user_alias" FROM "LiteLLM_UserTable" WHERE "user_id" = 'late'"#,
                &[]
            )
            .await
            .unwrap()
            .get::<_, String>(0),
        "after"
    );
}

#[tokio::test]
async fn per_user_callback_encrypted() {
    use super::postgres::PostgresBulk;
    use tokio_util::task::TaskTracker;
    let (_fixture, store) = fixtures::postgres::target_database().await;
    let session = store.session().await.unwrap();
    let tasks = TaskTracker::new();
    let (users, checker) = fixtures::single::effects(store, tasks.clone());
    let backend = PostgresBulk {
        users: &users,
        checker: &checker,
    };
    let request = Harness::decode(r#"{"users":[{"user_id":"target","metadata":{"logging":[{"callback_vars":{"api_key":"raw-secret"}}]}}]}"#).unwrap();
    let response = fixtures::single::run(&backend, &request).await;
    assert_eq!(response.successful_updates, 1);
    let metadata: String = session
        .query_one(
            r#"SELECT "metadata"::text FROM "LiteLLM_UserTable" WHERE "user_id" = 'target'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!metadata.contains("raw-secret"));
    assert!(metadata.contains("litellm_enc:"));
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn postgres_adapter_effects() {
    use super::effects::BulkEffects as _;
    use super::postgres::PostgresBulk;
    use fixtures::live::{Broadcasts, Records, invalidation, sink};
    use std::sync::Arc;
    use tokio_util::task::TaskTracker;
    let (_fixture, store) = fixtures::postgres::target_database().await;
    let tasks = TaskTracker::new();
    let (mut users, checker) = fixtures::single::effects(store, tasks.clone());
    let broadcasts = Arc::new(Broadcasts::default());
    let records = Arc::new(Records::default());
    users.invalidation = Some(Arc::new(invalidation(&broadcasts)));
    users.audit = Some(Arc::new(sink(&records, tasks.clone())));
    let backend = PostgresBulk {
        users: &users,
        checker: &checker,
    };
    assert!(backend.database_connected());
    assert_eq!(
        backend.snapshot().await.unwrap().first().unwrap().user_id,
        "target"
    );
    fixtures::live::observe_write(&backend).await;
    backend.evict_user("target").await.unwrap();
    assert_eq!(
        *broadcasts.0.lock().unwrap(),
        vec![vec![String::from("target")]]
    );
    fixtures::live::schedule_audit(&backend);
    tasks.close();
    tasks.wait().await;
    assert_eq!(
        records.0.lock().unwrap().first().unwrap().object_id,
        "caller"
    );
}

#[tokio::test]
async fn bulk_audit_sentence_not_stored() {
    use super::effects::BulkEffects as _;
    use super::postgres::PostgresBulk;
    use crate::user_update::effects::UserUpdateAudit;
    use betterlite_db::postgres_store::session::PostgresStore;
    use fixtures::live::{Records, sink};
    use std::sync::Arc;
    use tokio_util::task::TaskTracker;

    let tasks = TaskTracker::new();
    let (mut users, checker) =
        fixtures::single::effects(PostgresStore { pool: None }, tasks.clone());
    let records = Arc::new(Records::default());
    users.audit = Some(Arc::new(sink(&records, tasks.clone())));
    let backend = PostgresBulk {
        users: &users,
        checker: &checker,
    };
    backend
        .schedule_audit(UserUpdateAudit {
            user_id: String::from("caller"),
            changed_by: Some(String::from("header")),
            before_value: Some(String::from("Updated 1 users")),
            after_value: String::from("{}"),
        })
        .unwrap();
    tasks.close();
    tasks.wait().await;
    assert!(records.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn admin_may_change_role() {
    let harness = Harness::new(1);
    let result = harness
        .run(r#"{"all_users":true,"user_updates":{"user_role":"proxy_admin"}}"#)
        .await
        .unwrap();
    assert_eq!(result.successful_updates, 1);
}

#[tokio::test]
async fn non_admin_individual_no_role() {
    let mut harness = Harness::new(0);
    harness.caller.user_role = Some(UserRole::InternalUser);
    let result = harness
        .run(r#"{"users":[{"user_id":"self"}]}"#)
        .await
        .unwrap();
    assert_eq!(result.successful_updates, 1);
}

#[tokio::test]
async fn postgres_raw_metadata_rejected() {
    use super::store::update_all;
    use crate::key_patch_fields::Row;
    use betterlite_db::key_user_writes::columns::UserWrite;
    let (_fixture, store) = fixtures::postgres::database().await;
    let patch: Row = serde_json::from_str(r#"{"metadata":{"x":1}}"#).unwrap();
    let columns = fixtures::postgres::columns(&patch).unwrap();
    let failure = update_all(&store, &columns, &patch).await.unwrap_err();
    assert!(matches!(
        failure,
        BulkError::DirectJson { field: "metadata" }
    ));
    update_all(&store, &UserWrite::default(), &Row::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_duration_http_error() {
    let harness = Harness::new(1);
    let error = harness
        .run(r#"{"all_users":true,"user_updates":{"budget_duration":"invalid"}}"#)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 400);
    assert!(matches!(error, BulkError::HttpError { .. }));
    assert_eq!(harness.backend.events(), ["snapshot"]);
}

#[tokio::test]
async fn postgres_adapter_disconnected() {
    use super::effects::BulkEffects as _;
    use super::postgres::PostgresBulk;
    use crate::key_patch_fields::Row;
    use betterlite_db::postgres_store::session::PostgresStore;
    use tokio_util::task::TaskTracker;
    let tasks = TaskTracker::new();
    let (mut users, checker) =
        fixtures::single::effects(PostgresStore { pool: None }, tasks.clone());
    let patch = Row::new();
    users.stores = None;
    let disconnected = PostgresBulk {
        users: &users,
        checker: &checker,
    };
    assert!(!disconnected.database_connected());
    assert_eq!(disconnected.snapshot().await.unwrap_err().status(), 500);
    assert_eq!(
        disconnected.write_all(&patch).await.unwrap_err().status(),
        500
    );
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn postgres_adapter_password_and_result() {
    use super::effects::{BulkEffects as _, SnapshotUser};
    use super::postgres::PostgresBulk;
    use crate::key_patch_fields::Row;
    use betterlite_db::postgres_store::session::PostgresStore;
    use secrecy::SecretString;
    use tokio_util::task::TaskTracker;
    let tasks = TaskTracker::new();
    let (users, checker) = fixtures::single::effects(PostgresStore { pool: None }, tasks.clone());
    let backend = PostgresBulk {
        users: &users,
        checker: &checker,
    };
    let verdicts = backend
        .preflight(&[SecretString::from("weak")])
        .await
        .unwrap();
    assert!(verdicts.first().unwrap().error.is_some());
    let result = backend
        .result(
            &SnapshotUser {
                user_id: String::from("target"),
                user_email: None,
            },
            &Row::new(),
        )
        .unwrap();
    assert!(result.success);
    tasks.close();
    tasks.wait().await;
}
