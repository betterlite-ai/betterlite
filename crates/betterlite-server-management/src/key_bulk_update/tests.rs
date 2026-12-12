#![cfg(test)]

use crate::key_management::error::CaughtFailure;
use crate::key_management::error::DetailValue;
use crate::key_patch_fields::fixtures::database::TestDatabase;
use crate::key_regenerate::tests::log_capture::capture;
use crate::key_update_write::error::UpdateError;
use crate::key_update_write::fixtures::harness::Harness;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use betterlite_server_base::team_access::error::TeamAccessError;
use secrecy::SecretString;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as _;
use std::future::pending;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::timeout;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use rstest::rstest;
use rust_decimal::Decimal;

use super::request;
use betterlite_auth::auth_identity::records::Principal;

#[rstest]
#[case::absent(r#"{"key":"stored-hash"}"#, None)]
#[case::null(r#"{"key":"stored-hash","tags":null}"#, Some(JsonData::Null))]
#[case::empty(
    r#"{"key":"stored-hash","tags":[]}"#,
    Some(JsonData::Array(Vec::new()))
)]
fn bulk_presence(#[case] item: &str, #[case] tags: Option<JsonData>) {
    let document = format!(r#"{{"keys":[{item}]}}"#);
    let input = decode_key_request(document.as_bytes()).unwrap();
    let items = request::ordinary(&input).unwrap();
    let patch = UpdateKeyRequest::read(&items.first().unwrap().fields).unwrap();
    assert_eq!(patch.project().unwrap().supplied.get("tags"), tags.as_ref());
}

#[test]
fn bulk_presence_keeps_only_declared_fields() {
    let input = decode_key_request(
        br#"{"keys":[{"key":"stored-hash","budget_id":null,"max_budget":0,"team_id":null,"tags":[],"object_permission":null,"spend":12}]}"#,
    )
    .unwrap();
    let items = request::ordinary(&input).unwrap();
    let patch = UpdateKeyRequest::read(&items.first().unwrap().fields).unwrap();
    assert_eq!(
        patch.base.base.max_budget.flatten().unwrap().0,
        Decimal::ZERO
    );
    let supplied = patch.project().unwrap().supplied;
    assert_eq!(supplied.len(), 6);
    assert_eq!(supplied.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(supplied.get("team_id"), Some(&JsonData::Null));
    assert_eq!(supplied.get("object_permission"), Some(&JsonData::Null));
    assert_eq!(supplied.get("tags"), Some(&JsonData::Array(Vec::new())));
    assert!(!supplied.contains_key("spend"));
}

#[test]
fn bulk_item_contract_rejects_missing_key() {
    let input = decode_key_request(br#"{"keys":[{"tags":[]}]}"#).unwrap();
    request::ordinary(&input).err().unwrap();
}

#[rstest]
#[case::bulk_admin_only(false, false, 0, 403)]
#[case::bulk_no_db(true, false, 0, 500)]
#[case::bulk_empty(true, true, 0, 400)]
#[case::bulk_over_500(true, true, 501, 400)]
#[case::bulk_over_501(true, true, 502, 400)]
fn bulk_admission(
    #[case] admin: bool,
    #[case] database: bool,
    #[case] count: usize,
    #[case] status: u16,
) {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin,
        database,
        now: Utc::now(),
    };
    let error = super::admit(&batch, count).unwrap_err();
    assert!(matches!(error, BulkError::Http { status: actual, .. } if actual == status));
}

#[test]
fn bulk_exactly_500() {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    super::admit(&batch, 500).unwrap();
}

#[path = "fixtures/mod.rs"]
mod fixtures;
use super::error::BulkError;
use super::{Batch, bulk_update_keys, team::bulk_update_team_keys};
use betterlite_server_base::key_fields::bulk::BulkUpdateTeamKeysRequest;
use chrono::Utc;
use fixtures::Runtime;
use secrecy::ExposeSecret;

#[tokio::test]
async fn bulk_mixed_success() {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let response = bulk_update_keys(
        &decode_key_request(br#"{"keys":[{"key":"ok"},{"key":"fail"},{"key":"later"}]}"#).unwrap(),
        &batch,
    )
    .await
    .unwrap();
    assert_eq!(response.total_requested, 3);
    assert_eq!(response.successful_updates.len(), 2);
    assert_eq!(response.failed_updates.len(), 1);
    let failed = response.failed_updates.first().unwrap();
    assert_eq!(failed.key.expose_secret(), "fail");
    let info = &failed.key_info.as_ref().unwrap().0;
    assert!(!info.contains_key("token"));
    assert_eq!(
        info.get("key_alias"),
        Some(&JsonData::String(String::from("after")))
    );
    assert_eq!(
        *runtime.calls.lock().unwrap(),
        [
            "update:ok:false",
            "update:fail:false",
            "refetch:fail",
            "update:later:false"
        ]
    );
}

#[tokio::test]
async fn result_order() {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let response = bulk_update_keys(
        &decode_key_request(
            br#"{"keys":[{"key":"fail-a"},{"key":"z"},{"key":"fail-b"},{"key":"a"},{"key":"z"}]}"#,
        )
        .unwrap(),
        &batch,
    )
    .await
    .unwrap();
    fixtures::assert_result_order(&response);
    assert_eq!(
        runtime
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.as_str() == "update:z:false")
            .count(),
        2
    );
}

#[test]
fn duplicate_selection() {
    let hash = hash_token_if_needed("sk-secret");
    let ids = vec![
        String::from("sk-secret"),
        hash,
        String::from("other"),
        String::from("other"),
    ];
    let unique = super::selection::deduplicate(&ids);
    assert_eq!(
        unique
            .iter()
            .map(ExposeSecret::expose_secret)
            .collect::<Vec<_>>(),
        ["sk-secret", "other"]
    );
}

#[rstest]
#[case::absent(r#"{"team_id":"t","update_fields":{"tags":[]}}"#)]
#[case::both(
    r#"{"team_id":"t","key_ids":["x"],"all_keys_in_team":true,"update_fields":{"tags":[]}}"#
)]
#[case::empty(r#"{"team_id":"t","key_ids":[],"update_fields":{"tags":[]}}"#)]
fn team_selection_required(#[case] document: &str) {
    BulkUpdateTeamKeysRequest::read(&decode_key_request(document.as_bytes()).unwrap()).unwrap_err();
}

#[tokio::test]
async fn non_admin_selection_denied() {
    let runtime = Runtime {
        rows: Vec::new(),
        calls: Mutex::new(Vec::new()),
        deny: true,
        refetch_error: false,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: false,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error, BulkError::Http { status: 403, .. }));
    assert_eq!(
        *runtime.calls.lock().unwrap(),
        ["active:t", "authorize:__team_scope_auth_check__"]
    );
}

#[tokio::test]
async fn team_failure_uses_snapshot() {
    let runtime = Runtime {
        rows: vec![fixtures::stored(
            r#"{"token":"fail","team_id":"t","key_alias":"before","organization_id":"org","policies":["p"],"aliases":"{\"alias\":\"model\"}"}"#,
        )],
        calls: Mutex::new(Vec::new()),
        deny: false,
        refetch_error: false,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","key_ids":["fail","missing","fail"],"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let response = bulk_update_team_keys(&data, &batch).await.unwrap();
    assert_eq!(response.total_requested, 2);
    assert!(response.successful_updates.is_empty());
    assert_eq!(response.failed_updates.len(), 2);
    fixtures::assert_snapshot(&response);
    assert_eq!(
        *runtime.calls.lock().unwrap(),
        ["explicit:t:fail,missing", "update:fail:true"]
    );
}

#[tokio::test]
async fn failure_refetch_swallowed() {
    let runtime = Runtime {
        rows: Vec::new(),
        calls: Mutex::new(Vec::new()),
        deny: false,
        refetch_error: true,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let response = bulk_update_keys(
        &decode_key_request(br#"{"keys":[{"key":"fail"}]}"#).unwrap(),
        &batch,
    )
    .await
    .unwrap();
    assert_eq!(response.failed_updates.len(), 1);
    assert!(response.failed_updates.first().unwrap().key_info.is_none());
}

#[tokio::test]
async fn partial_db_failure() {
    let mut harness = Harness::new().await;
    harness.existing = None;
    harness.database.execute(r#"ALTER TABLE "LiteLLM_VerificationToken" ADD CONSTRAINT reject_budget CHECK (max_budget IS DISTINCT FROM 13)"#,&[]).await;
    let runtime = fixtures::PostgresRuntime(harness);
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let response = bulk_update_keys(&decode_key_request(br#"{"keys":[{"key":"stored-hash","max_budget":10},{"key":"stored-hash","max_budget":13},{"key":"stored-hash","max_budget":20}]}"#).unwrap(),&batch).await.unwrap();
    assert_eq!(response.total_requested, 3);
    assert_eq!(response.successful_updates.len(), 2);
    assert_eq!(response.failed_updates.len(), 1);
    let failed = response
        .failed_updates
        .first()
        .unwrap()
        .key_info
        .as_ref()
        .unwrap();
    let budget: Decimal =
        serde_json::from_str(&serde_json::to_string(&failed.0["max_budget"]).unwrap()).unwrap();
    assert_eq!(budget, Decimal::from(10_u32));
    assert_eq!(failed.0["metadata"], JsonData::Object(BTreeMap::new()));
    let final_row = runtime.0.database.key_row("stored-hash").await.unwrap();
    let final_budget: Decimal =
        serde_json::from_str(&serde_json::to_string(&final_row["max_budget"]).unwrap()).unwrap();
    assert_eq!(final_budget, Decimal::from(20_u32));
    assert_eq!(final_row["metadata"], JsonData::Object(BTreeMap::new()));
    runtime.0.database.close().await;
}

#[tokio::test]
async fn json_text_columns_store_documents() {
    let harness = Harness::new().await;
    let returned = harness
        .run(r#"{"key":"stored-hash","router_settings":{"num_retries":2},"budget_limits":[]}"#)
        .await
        .unwrap();
    let stored = harness.database.key_row("stored-hash").await.unwrap();
    harness.database.close().await;
    let settings: JsonData = serde_json::from_str(r#"{"num_retries":2}"#).unwrap();
    assert_eq!(returned.get("router_settings"), Some(&settings));
    assert_eq!(stored.get("router_settings"), Some(&settings));
    assert_eq!(stored.get("budget_limits"), Some(&JsonData::Null));
}

#[tokio::test]
async fn team_all_active() {
    let database = TestDatabase::start().await;
    database
        .execute(
            r#"ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN blocked BOOLEAN"#,
            &[],
        )
        .await;
    let now = Utc::now();
    database.execute(r#"INSERT INTO "LiteLLM_VerificationToken" (token,team_id,blocked,expires) VALUES ('z','t',false,NULL),('a','t',NULL,NULL),('blocked','t',true,NULL),('equal','t',false,$1),('expired','t',false,$1 - INTERVAL '1 second'),('future','t',false,$1 + INTERVAL '1 second'),('other','elsewhere',false,NULL)"#,&[&now.naive_utc()]).await;
    let found = super::rows::select(
        Some(database.prisma()),
        super::selection::Query::Active { team_id: "t", now },
    )
    .await
    .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|row| row.row.token.as_ref().unwrap().expose_secret())
            .collect::<Vec<_>>(),
        ["a", "future", "z"]
    );
    let spend = serde_json::to_string(&found.first().unwrap().snapshot["spend"]).unwrap();
    assert_eq!(spend, "0.0");
    let hashes = ["blocked", "equal", "expired", "other"].map(str::to_owned);
    let explicit = super::rows::select(
        Some(database.prisma()),
        super::selection::Query::Explicit {
            team_id: "t",
            hashes: &hashes,
        },
    )
    .await
    .unwrap();
    let names: BTreeSet<&str> = explicit
        .iter()
        .map(|row| row.row.token.as_ref().unwrap().expose_secret())
        .collect();
    assert_eq!(names, BTreeSet::from(["blocked", "equal", "expired"]));
    database.close().await;
}

#[rstest]
#[case::limit(500, true)]
#[case::over(501, false)]
#[case::over_501(502, false)]
#[tokio::test]
async fn team_input_limit(#[case] count: usize, #[case] accepted: bool) {
    let runtime = Runtime {
        rows: vec![fixtures::stored(r#"{"token":"same","team_id":"t"}"#)],
        calls: Mutex::new(Vec::new()),
        deny: false,
        refetch_error: false,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let mut data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(br#"{"team_id":"t","key_ids":["same"],"update_fields":{"tags":[]}}"#)
            .unwrap(),
    )
    .unwrap();
    data.key_ids = Some(vec![String::from("same"); count]);
    let outcome = bulk_update_team_keys(&data, &batch).await;
    if accepted {
        assert_eq!(outcome.unwrap().total_requested, 1);
    } else {
        assert!(matches!(
            outcome.err().unwrap(),
            BulkError::Http { status: 400, .. }
        ));
        assert!(runtime.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn team_all_over_limit() {
    let runtime = Runtime {
        rows: vec![fixtures::stored(r#"{"token":"same","team_id":"t"}"#); 501],
        calls: Mutex::new(Vec::new()),
        deny: false,
        refetch_error: false,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: false,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error, BulkError::Http { status: 400, .. }));
    assert_eq!(*runtime.calls.lock().unwrap(), ["active:t"]);
}

#[rstest]
#[case::http_dict(DetailValue::Error(String::from("detail")))]
#[case::http_string(DetailValue::Text(String::from("detail")))]
fn failure_http_detail(#[case] detail: DetailValue) {
    let error = BulkError::from(UpdateError::Http {
        status: 400,
        detail,
    });
    let failed = super::failure::failed(SecretString::from("key"), &error, None);
    assert_eq!(failed.failed_reason, "detail");
    assert!(failed.key_info.is_none());
}

#[test]
fn failure_proxy_message() {
    let access = TeamAccessError::NotTeamMember {
        team_id: String::from("t"),
        route: String::from("/key/update"),
    };
    let proxy = access.proxy_exception().unwrap();
    let message = proxy.message.clone();
    let failure = CaughtFailure::Proxy(Box::new(proxy));
    let error = BulkError::from(UpdateError::Validation(failure));
    let failed = super::failure::failed(SecretString::from(""), &error, None);
    assert_eq!(failed.failed_reason, message);
}

#[test]
fn bulk_logs_redacted() {
    let (captured, _guard) = capture(tracing::Level::ERROR);
    let key = "sk-very-secret-credential";
    let hash = hash_token_if_needed(key);
    let detail = DetailValue::Error(format!("rejected {key} {hash}"));
    let error = BulkError::from(UpdateError::Http {
        status: 400,
        detail,
    });
    let failure = super::failure::failed(SecretString::from(key), &error, None);
    assert_eq!(failure.failed_reason, "rejected [redacted] [redacted]");
    let text = captured.contents();
    assert!(text.contains("a bulk key update failed"));
    assert!(!text.contains(key));
    assert!(!text.contains(&hash));
    assert!(!text.contains(hash.get(..12).unwrap()));
}

#[tokio::test]
async fn passthrough_before_empty() {
    let runtime = Runtime::default();
    let mut identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    identity.roles.clear();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: false,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(&decode_key_request(br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"metadata":{"allowed_passthrough_routes":["/private"]}}}"#).unwrap()).unwrap();
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error, BulkError::Guard(_)));
    assert_eq!(
        *runtime.calls.lock().unwrap(),
        ["active:t", "authorize:__team_scope_auth_check__"]
    );
}

#[tokio::test]
async fn empty_team_still_authorizes() {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: false,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error, BulkError::Http { status: 404, .. }));
    assert_eq!(
        *runtime.calls.lock().unwrap(),
        ["active:t", "authorize:__team_scope_auth_check__"]
    );
}

#[tokio::test]
async fn native_executor_ports() {
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    fixtures::native::exercise(&identity).await;
}

#[tokio::test]
async fn team_all_exactly_500() {
    let runtime = Runtime {
        rows: vec![fixtures::stored(r#"{"token":"same","team_id":"t"}"#); 500],
        calls: Mutex::new(Vec::new()),
        deny: false,
        refetch_error: false,
    };
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let response = bulk_update_team_keys(&data, &batch).await.unwrap();
    assert_eq!(response.total_requested, 500);
    assert_eq!(response.successful_updates.len(), 500);
    assert!(response.failed_updates.is_empty());
    assert_eq!(
        response
            .successful_updates
            .first()
            .unwrap()
            .key
            .expose_secret(),
        "same"
    );
}

#[rstest]
#[case::database_first(false, "", 500)]
#[case::empty_team(true, "", 400)]
#[tokio::test]
async fn team_admission_order(#[case] database: bool, #[case] team_id: &str, #[case] status: u16) {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database,
        now: Utc::now(),
    };
    let mut data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    data.team_id = team_id.to_owned();
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error,BulkError::Http {status:actual,..} if actual==status));
    assert!(runtime.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn team_scan_caps_at_501() {
    let database = TestDatabase::start().await;
    database
        .execute(
            r#"ALTER TABLE "LiteLLM_VerificationToken" ADD COLUMN blocked BOOLEAN"#,
            &[],
        )
        .await;
    database.execute(r#"INSERT INTO "LiteLLM_VerificationToken" (token,team_id,blocked) SELECT lpad(i::text,4,'0'), 't', false FROM generate_series(1,502) i"#,&[]).await;
    let selected = super::rows::select(
        Some(database.prisma()),
        super::selection::Query::Active {
            team_id: "t",
            now: Utc::now(),
        },
    )
    .await
    .unwrap();
    assert_eq!(selected.len(), 501);
    let first = selected.first().unwrap().row.token.as_ref().unwrap();
    let last = selected.last().unwrap().row.token.as_ref().unwrap();
    assert_eq!(first.expose_secret(), "0001");
    assert_eq!(last.expose_secret(), "0501");
    database.close().await;
}

#[tokio::test]
async fn team_input_limit_even_all() {
    let runtime = Runtime::default();
    let identity = serde_json::from_str::<Principal>(fixtures::PRINCIPAL).unwrap();
    let batch = Batch {
        runtime: &runtime,
        principal: &identity,
        admin: true,
        database: true,
        now: Utc::now(),
    };
    let mut data = BulkUpdateTeamKeysRequest::read(
        &decode_key_request(
            br#"{"team_id":"t","all_keys_in_team":true,"update_fields":{"tags":[]}}"#,
        )
        .unwrap(),
    )
    .unwrap();
    data.key_ids = Some(vec![String::from("same"); 501]);
    let error = bulk_update_team_keys(&data, &batch).await.err().unwrap();
    assert!(matches!(error, BulkError::Http { status: 400, .. }));
    assert!(runtime.calls.lock().unwrap().is_empty());
}

#[test]
fn prisma_snapshot_preserves_relations() {
    let fields = serde_json::from_str(
        r#"{"organization_id":"org","policies":["p"],"object_permission":{"mcp_servers":["mcp"]}}"#,
    )
    .unwrap();
    let record = super::rows::prisma_record(fields);
    assert_eq!(
        record.get("organization_id"),
        Some(&JsonData::String(String::from("org")))
    );
    assert_eq!(record.get("litellm_budget_table"), Some(&JsonData::Null));
    assert_eq!(record.get("litellm_project_table"), Some(&JsonData::Null));
    assert_eq!(
        record.get("litellm_organization_table"),
        Some(&JsonData::Null)
    );
    assert_eq!(record.get("jwt_key_mappings"), Some(&JsonData::Null));
    assert!(matches!(
        record.get("object_permission"),
        Some(JsonData::Object(_))
    ));
    assert_eq!(
        record.get("policies"),
        Some(&JsonData::Array(vec![JsonData::String(String::from("p"))]))
    );
}

#[test]
fn prisma_float_columns_stay_floats() {
    let fields = serde_json::from_str(
        r#"{"spend":0,"total_spend":3,"max_budget":4,"max_parallel_requests":5,"litellm_budget_table":{"max_budget":4,"soft_budget":0,"temp_budget_increase":0.5}}"#,
    )
    .unwrap();
    let record = super::rows::prisma_record(fields);
    assert_eq!(serde_json::to_string(&record["spend"]).unwrap(), "0.0");
    assert_eq!(
        serde_json::to_string(&record["total_spend"]).unwrap(),
        "3.0"
    );
    assert_eq!(serde_json::to_string(&record["max_budget"]).unwrap(), "4.0");
    assert_eq!(
        serde_json::to_string(&record["max_parallel_requests"]).unwrap(),
        "5"
    );
    assert_eq!(
        serde_json::to_string(&record["litellm_budget_table"]).unwrap(),
        r#"{"max_budget":4.0,"soft_budget":0.0,"temp_budget_increase":0.5}"#
    );
}

#[test]
fn prisma_timestamp_columns_mark_utc() {
    let fields = serde_json::from_str(
        r#"{"spend":0,"total_spend":3,"max_budget":"NaN","expires":"2100-01-01T00:00:00.120","budget_reset_at":"2100-01-02T00:00:00","created_at":"2100-01-03T00:00:00.5","updated_at":"2100-01-04T00:00:00.12","settings_updated_at":"2100-01-05T00:00:00","last_active":"2100-01-06T00:00:00.1","last_rotation_at":"2100-01-07T00:00:00","key_rotation_at":"2100-01-08T00:00:00","litellm_budget_table":{"max_budget":4,"soft_budget":0,"temp_budget_increase":0.5,"budget_reset_at":"2100-02-01T00:00:00","created_at":"2100-02-02T00:00:00.5","updated_at":"2100-02-03T00:00:00.25","temp_budget_expiry":"2100-02-04T00:00:00"}}"#,
    )
    .unwrap();
    let record = super::rows::prisma_record(fields);
    assert_eq!(
        serde_json::to_string(&record).unwrap(),
        r#"{"budget_reset_at":"2100-01-02T00:00:00Z","created_at":"2100-01-03T00:00:00.500000Z","expires":"2100-01-01T00:00:00.120000Z","jwt_key_mappings":null,"key_rotation_at":"2100-01-08T00:00:00Z","last_active":"2100-01-06T00:00:00.100000Z","last_rotation_at":"2100-01-07T00:00:00Z","litellm_budget_table":{"budget_reset_at":"2100-02-01T00:00:00Z","created_at":"2100-02-02T00:00:00.500000Z","max_budget":4.0,"soft_budget":0.0,"temp_budget_expiry":"2100-02-04T00:00:00Z","temp_budget_increase":0.5,"updated_at":"2100-02-03T00:00:00.250000Z"},"litellm_organization_table":null,"litellm_project_table":null,"max_budget":"NaN","object_permission":null,"settings_updated_at":"2100-01-05T00:00:00Z","spend":0.0,"total_spend":3.0,"updated_at":"2100-01-04T00:00:00.120000Z"}"#
    );
}

#[tokio::test]
async fn timeout_preserves_source() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let error = BulkError::from(elapsed);
    assert!(matches!(error, BulkError::Timeout(_)));
    assert_eq!(error.to_string(), "key query timed out");
    assert!(error.source().is_some());
}
