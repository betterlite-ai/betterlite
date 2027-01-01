#![cfg(test)]

mod fixtures;
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::Region;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use rstest::rstest;
use rust_decimal::Decimal;

use self::fixtures::database::TestDatabase;
use self::support::{
    ContextFixture, FailAt, FailingCache, FailingStore, MemoryStore, REGISTRY_KEY, RecordingCache,
    blocked_customer, capture_warnings, create, customer, request,
};
use super::budget::new_budget_request;
use super::cache::end_user_cache_keys;
use super::error::{BlockError, CustomerCreateError, StoreError};
use super::permissions::{
    DbObjectPermissionUpdates, ObjectPermissionUpdates, apply_customer_permission,
};
use super::rows::{
    BlockUsersResponse, CustomerResponse, DeleteCustomersResponse, UnblockUsersResponse,
};
use super::service::{block_customers, unblock_error_message};
use super::store::PostgresCustomerStore;
use crate::object_permissions::error::ObjectPermissionError;
use crate::proxy_request_contracts::budget::BudgetNewRequest;

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the case value is JSON")
}

fn json_data(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the case value is JSON")
}

fn object(text: &str) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = json_data(text) else {
        panic!("the case value is a JSON object");
    };
    fields
}

fn budget_request(text: &str) -> BudgetNewRequest {
    BudgetNewRequest::from_value(&json(text)).expect("the budget request decodes")
}

async fn stored_row(database: &TestDatabase, user_id: &str) -> JsonValue {
    let text = database
        .end_user(user_id)
        .await
        .expect("the end-user row is stored");
    serde_json::from_str(&text).expect("the stored row is JSON")
}

#[tokio::test]
async fn postgres_customer_rows() {
    let database = TestDatabase::start().await;
    let store = PostgresCustomerStore {
        stores: database.stores(),
    };
    let fixture = ContextFixture::new();

    // each case gets its own recorder, so one create's eviction never reads as another's
    insert_defaults(&database, &store, &RecordingCache::default(), &fixture).await;

    insert_supplied_budget(&database, &store, &RecordingCache::default(), &fixture).await;

    insert_generated_budget(&database, &store, &RecordingCache::default(), &fixture).await;

    insert_fallback_budget(&database, &store, &RecordingCache::default(), &fixture).await;

    insert_with_permission(&store, &RecordingCache::default(), &fixture).await;

    block_round_trip(&store, &RecordingCache::default()).await;

    database.close().await;
}

async fn insert_defaults(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let defaults = create(
        &request(r#"{"user_id": "cust-default"}"#),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    assert_eq!(defaults.user_id, "cust-default");
    assert!(!defaults.blocked.0);
    assert_eq!(defaults.spend, Decimal::ZERO);
    assert_eq!(defaults.alias, None);
    assert_eq!(defaults.budget_id, None);
    assert_eq!(defaults.litellm_budget_table, None);
    assert_eq!(defaults.object_permission, None);
    let stored = stored_row(database, "cust-default").await;
    assert_eq!(stored["user_id"], "cust-default");
    assert_eq!(stored["blocked"], false);
    assert!(stored["budget_id"].is_null());
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:cust-default".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]]
    );
}

async fn insert_supplied_budget(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    database.seed_budget("budget-supplied", 5.0).await;
    let supplied = create(
        &request(
            r#"{"user_id": "cust-supplied", "budget_id": "budget-supplied", "alias": "Alias",
                "spend": 1.5, "allowed_model_region": "eu", "blocked": true}"#,
        ),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    assert_eq!(supplied.budget_id.as_deref(), Some("budget-supplied"));
    assert_eq!(supplied.alias.as_deref(), Some("Alias"));
    assert!(supplied.blocked.0);
    assert_eq!(supplied.allowed_model_region, Some(Region::Eu));
    assert_eq!(supplied.spend, Decimal::new(15, 1));
    let table = supplied
        .litellm_budget_table
        .as_ref()
        .expect("the supplied budget is included");
    assert_eq!(table.budget.max_budget, Some(Decimal::from(5_i32)));
    let encoded = serde_json::to_value(&supplied).unwrap();
    assert!(encoded["litellm_budget_table"].get("created_by").is_none());
    assert!(encoded["litellm_budget_table"].get("updated_by").is_none());
    assert!(
        encoded["litellm_budget_table"]
            .get("budget_reset_at")
            .is_some()
    );
    assert!(encoded["litellm_budget_table"].get("created_at").is_some());
}

async fn insert_generated_budget(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let generated = create(
        &request(
            r#"{"user_id": "cust-generated", "max_budget": 12.5, "tpm_limit": 0,
                "budget_duration": "1h"}"#,
        ),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    let budget_id = generated
        .budget_id
        .clone()
        .expect("the created budget is attached");
    let table = generated
        .litellm_budget_table
        .as_ref()
        .expect("the created budget is included");
    assert_eq!(table.budget.max_budget, Some(Decimal::new(125, 1)));
    assert_eq!(table.budget.tpm_limit, Some(0));
    assert!(table.budget_reset_at.is_some());
    assert_eq!(
        database.budget_actor(&budget_id).await,
        ("admin".to_owned(), "admin".to_owned())
    );
}

async fn insert_fallback_budget(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let fallback = create(
        &request(r#"{"user_id": "cust-fallback", "max_budget": 1}"#),
        store,
        cache,
        &fixture.context(None, &[]),
    )
    .await
    .unwrap();
    let fallback_id = fallback.budget_id.expect("the created budget is attached");
    assert_eq!(
        database.budget_actor(&fallback_id).await,
        ("default_user_id".to_owned(), "default_user_id".to_owned())
    );
}

async fn insert_with_permission(
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let permitted = create(
        &request(r#"{"user_id": "cust-permitted", "object_permission": {"models": ["gpt-4"]}}"#),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    assert!(permitted.object_permission_id.is_some());
    assert!(
        permitted.object_permission.is_some(),
        "the created permission row is included on the response"
    );
}

async fn block_round_trip(store: &PostgresCustomerStore, cache: &RecordingCache) {
    let ids = ["one".to_owned(), "two".to_owned(), "one".to_owned()];
    let blocked = block_customers(&ids, store, cache).await.unwrap();
    assert_eq!(
        blocked
            .iter()
            .map(|row| row.user_id.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two", "one"]
    );
    assert!(blocked.iter().all(|row| row.blocked.0));
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:one".to_owned(),
            "end_user_id:two".to_owned(),
            "end_user_id:one".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]]
    );

    let empty = block_customers(&[], store, cache).await.unwrap();
    assert!(empty.is_empty());
    assert_eq!(cache.take(), vec![vec![REGISTRY_KEY.to_owned()]]);
}

#[tokio::test]
async fn postgres_customer_failures() {
    let database = TestDatabase::start().await;
    let store = PostgresCustomerStore {
        stores: database.stores(),
    };
    let fixture = ContextFixture::new();
    let cache = RecordingCache::default();

    failed_block_keeps_the_first_upsert(&database, &store, &cache).await;
    duplicate_keeps_the_orphan_budget(&database, &store, &cache, &fixture).await;
    failed_budget_insert_writes_no_customer(&database, &store, &cache, &fixture).await;
    failed_cache_eviction_keeps_the_customer(&database, &store, &fixture).await;

    database.close().await;
}

async fn failed_block_keeps_the_first_upsert(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
) {
    let failing_block = FailingStore::new(store, FailAt::SecondUpsert);
    let error = block_customers(
        &["kept".to_owned(), "lost".to_owned()],
        &failing_block,
        cache,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, BlockError::Store(_)));
    assert!(database.end_user("kept").await.is_some());
    assert!(database.end_user("lost").await.is_none());
    assert!(cache.take().is_empty(), "a failed block never evicts keys");
}

async fn duplicate_keeps_the_orphan_budget(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let (budgets_before, _) = database.budget_counts().await;
    create(
        &request(r#"{"user_id": "taken", "max_budget": 3}"#),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    let error = create(
        &request(r#"{"user_id": "taken", "max_budget": 4}"#),
        store,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerCreateError::Duplicate { user_id } if user_id == "taken"));
    let (budgets_after, orphan_budgets) = database.budget_counts().await;
    assert_eq!(budgets_after, budgets_before.saturating_add(2));
    assert!(orphan_budgets >= 1);
}

async fn failed_budget_insert_writes_no_customer(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    cache: &RecordingCache,
    fixture: &ContextFixture,
) {
    let (budgets_before, _) = database.budget_counts().await;
    let failing_budget = FailingStore::new(store, FailAt::CreateBudget);
    let error = create(
        &request(r#"{"user_id": "budget-fails", "max_budget": 1}"#),
        &failing_budget,
        cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerCreateError::BudgetCreate(_)));
    assert!(database.end_user("budget-fails").await.is_none());
    let (budgets_after, _) = database.budget_counts().await;
    assert_eq!(budgets_after, budgets_before);
}

async fn failed_cache_eviction_keeps_the_customer(
    database: &TestDatabase,
    store: &PostgresCustomerStore,
    fixture: &ContextFixture,
) {
    let error = create(
        &request(r#"{"user_id": "cache-fails"}"#),
        store,
        &FailingCache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerCreateError::Cache(_)));
    assert!(database.end_user("cache-fails").await.is_some());
}

#[tokio::test]
async fn a_non_duplicate_insert_failure_keeps_the_store_error() {
    let fixture = ContextFixture::new();
    let store = MemoryStore::keeping(customer("insert-fails"));
    let failing = FailingStore::new(&store, FailAt::CreateEndUser);
    let cache = RecordingCache::default();
    let error = create(
        &request(r#"{"user_id": "insert-fails"}"#),
        &failing,
        &cache,
        &fixture.context(None, &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        CustomerCreateError::Store(StoreError::Unavailable { .. })
    ));
}

#[tokio::test]
async fn permission_residue_warns() {
    let fixture = ContextFixture::new();
    let store = MemoryStore::keeping(customer("kept"));
    let cache = RecordingCache::default();
    let (log, _guard) = capture_warnings();

    let response = create(
        &request(r#"{"user_id": "kept", "object_permission": {"mcp_servers": ["server-1"]}}"#),
        &store,
        &cache,
        &fixture.context(Some("admin"), &[]),
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "kept");
    let created = store.created().expect("the insert data was recorded");
    assert!(!created.contains_key("object_permission"));
    assert!(!created.contains_key("object_permission_id"));
    assert_eq!(
        store.permission_seen(),
        Some(json_data(r#"{"mcp_servers": ["server-1"]}"#))
    );
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(
        output.contains("object_permission still in new_end_user_obj after _set_object_permission"),
        "the residue warning is logged: {output}"
    );
}

struct FixedPermissions {
    result: Option<String>,
    called: AtomicBool,
    existing: Mutex<Option<String>>,
}

impl FixedPermissions {
    fn none() -> Self {
        Self {
            result: None,
            called: AtomicBool::new(false),
            existing: Mutex::new(None),
        }
    }

    fn called(&self) -> bool {
        self.called.load(Ordering::SeqCst)
    }

    fn existing(&self) -> Option<String> {
        self.existing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ObjectPermissionUpdates for FixedPermissions {
    async fn update_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
    ) -> Result<Option<String>, ObjectPermissionError> {
        self.called.store(true, Ordering::SeqCst);
        *self.existing.lock().unwrap_or_else(PoisonError::into_inner) =
            existing_object_permission_id.map(str::to_owned);
        data.remove("object_permission");
        Ok(self.result.clone())
    }
}

#[tokio::test]
async fn permission_result_none() {
    let permissions = FixedPermissions::none();
    let mut values = object(r#"{"object_permission": {"mcp_servers": ["server-1"]}}"#);
    let mut update = object(r#"{"user_id": "kept"}"#);
    apply_customer_permission(
        &mut values,
        Some("existing-permission"),
        &mut update,
        &permissions,
    )
    .await
    .unwrap();
    assert!(permissions.called());
    assert_eq!(
        permissions.existing(),
        Some("existing-permission".to_owned())
    );
    assert!(
        !update.contains_key("object_permission_id"),
        "a None result never writes or clears the permission id"
    );
    assert_eq!(
        update.get("user_id"),
        Some(&JsonData::String("kept".to_owned()))
    );

    let idle = FixedPermissions::none();
    let mut absent_values = object(r#"{"user_id": "kept"}"#);
    let mut absent_update = BTreeMap::new();
    apply_customer_permission(&mut absent_values, None, &mut absent_update, &idle)
        .await
        .unwrap();
    assert!(!idle.called(), "an absent key never reaches B816");
    assert!(absent_update.is_empty());
}

#[tokio::test]
async fn permission_updates_need_a_prisma_client() {
    let updates = DbObjectPermissionUpdates {
        client: None,
        registry: &[],
    };
    let mut values = object(r#"{"object_permission": {"models": ["gpt-4"]}}"#);
    let error = updates
        .update_object_permission(&mut values, None)
        .await
        .unwrap_err();
    assert!(matches!(error, ObjectPermissionError::PrismaClientMissing));
}

#[test]
fn end_user_cache_keys_keep_every_id_then_the_registry() {
    assert_eq!(end_user_cache_keys(&[]), vec![REGISTRY_KEY.to_owned()]);
    assert_eq!(
        end_user_cache_keys(&["a".to_owned(), "b".to_owned()]),
        vec![
            "end_user_id:a".to_owned(),
            "end_user_id:b".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]
    );
}

#[test]
fn response_contracts_keep_the_pinned_fields() {
    let blocked = serde_json::to_value(BlockUsersResponse {
        blocked_users: vec![blocked_customer("a")],
    })
    .unwrap();
    assert_eq!(blocked["blocked_users"][0]["user_id"], "a");
    assert_eq!(blocked["blocked_users"][0]["blocked"], true);
    let unblock = serde_json::to_value(UnblockUsersResponse {
        blocked_users: vec!["a".to_owned()],
    })
    .unwrap();
    assert_eq!(unblock, json(r#"{"blocked_users": ["a"]}"#));
    let delete = serde_json::to_value(DeleteCustomersResponse {
        deleted_customers: 2,
        message: "removed".to_owned(),
    })
    .unwrap();
    assert_eq!(
        delete,
        json(r#"{"deleted_customers": 2, "message": "removed"}"#)
    );
}

#[test]
fn a_null_budget_amount_decodes_as_unset() {
    let row = json(
        r#"{"user_id": "u", "blocked": false, "spend": 0,
            "litellm_budget_table": {"budget_id": "b", "soft_budget": null, "max_budget": 5,
                "temp_budget_increase": null, "budget_reset_at": "2026-01-02T00:00:00",
                "created_at": "2026-01-01T00:00:00"}}"#,
    );
    let response: CustomerResponse = serde_json::from_value(row).expect("the include row decodes");
    let table = response
        .litellm_budget_table
        .expect("the budget include is kept");
    assert_eq!(table.budget.soft_budget, None);
    assert_eq!(table.budget.max_budget, Some(Decimal::from(5_i32)));
    assert_eq!(table.budget.temp_budget_increase, None);
    assert!(table.budget_reset_at.is_some());
}

#[test]
fn budget_include_timestamps_use_pydantic_json_form() {
    let row = json(
        r#"{"user_id": "u", "blocked": false, "spend": 0,
            "litellm_budget_table": {"budget_id": "b", "max_budget": 5,
                "budget_reset_at": "2030-01-01T00:00:00",
                "temp_budget_expiry": "2030-02-03T04:05:06.123456",
                "created_at": "2026-01-01T00:00:00+02:00"}}"#,
    );
    let response: CustomerResponse = serde_json::from_value(row).expect("the include row decodes");
    let encoded = serde_json::to_value(&response).expect("the response encodes");
    let table = &encoded["litellm_budget_table"];
    assert_eq!(table["budget_reset_at"], "2030-01-01T00:00:00Z");
    assert_eq!(table["temp_budget_expiry"], "2030-02-03T04:05:06.123456Z");
    assert_eq!(table["created_at"], "2026-01-01T00:00:00+02:00");

    let null_reset = json(
        r#"{"user_id": "u", "blocked": false, "spend": 0,
            "litellm_budget_table": {"budget_id": "b", "budget_reset_at": null,
                "created_at": "2026-01-01T00:00:00"}}"#,
    );
    let null_response: CustomerResponse =
        serde_json::from_value(null_reset).expect("the null reset decodes");
    let null_encoded = serde_json::to_value(&null_response).expect("the response encodes");
    assert_eq!(
        null_encoded["litellm_budget_table"]["budget_reset_at"],
        JsonValue::Null
    );
    assert_eq!(
        null_encoded["litellm_budget_table"]["temp_budget_expiry"],
        JsonValue::Null
    );
}

#[test]
fn empty_budget_fields_yield_no_budget_request() {
    let fixture = ContextFixture::new();
    assert!(
        new_budget_request(&budget_request("{}"), &fixture.budget())
            .unwrap()
            .is_none()
    );
    assert!(
        new_budget_request(
            &budget_request(r#"{"max_budget": null}"#),
            &fixture.budget()
        )
        .unwrap()
        .is_none()
    );
    assert!(
        new_budget_request(
            &budget_request(r#"{"budget_id": "only-the-key"}"#),
            &fixture.budget()
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn zero_budget_fields_count_as_supplied() {
    let fixture = ContextFixture::new();
    let plan = new_budget_request(
        &budget_request(r#"{"max_budget": 0, "tpm_limit": 0}"#),
        &fixture.budget(),
    )
    .unwrap()
    .expect("zero values still create a budget");
    assert!(matches!(
        plan.data.get("max_budget"),
        Some(JsonData::Number(_))
    ));
    assert_eq!(plan.data.get("tpm_limit"), Some(&json_data("0")));
    assert!(!plan.data.contains_key("budget_id"));
    assert!(!plan.data.contains_key("model_max_budget"));
}

#[rstest]
#[case::empty_map(r#"{"model_max_budget": {}}"#)]
#[case::populated_map(r#"{"model_max_budget": {"gpt-4": {"max_budget": 1.5}}}"#)]
#[case::with_max_budget(r#"{"model_max_budget": {}, "max_budget": 4}"#)]
#[test]
fn a_supplied_model_max_budget_is_rejected(#[case] body: &str) {
    let fixture = ContextFixture::new();
    let error = new_budget_request(&budget_request(body), &fixture.budget()).unwrap_err();
    assert!(
        matches!(error, CustomerCreateError::ModelMaxBudget),
        "{body}: {error:?}"
    );
}

#[test]
fn an_explicit_null_model_max_budget_is_not_supplied() {
    let fixture = ContextFixture::new();
    assert!(
        new_budget_request(
            &budget_request(r#"{"model_max_budget": null}"#),
            &fixture.budget()
        )
        .unwrap()
        .is_none(),
        "an explicit null is not a supplied model budget"
    );
}

#[test]
fn an_invalid_duration_wins_over_a_model_max_budget() {
    let fixture = ContextFixture::new();
    let error = new_budget_request(
        &budget_request(r#"{"budget_duration": "soon", "model_max_budget": {}}"#),
        &fixture.budget(),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        CustomerCreateError::Guard(ManagementGuardError::BudgetDuration { .. })
    ));
}

#[test]
fn a_duration_sets_the_reset_offset_from_now() {
    let fixture = ContextFixture::new();
    let plan = new_budget_request(
        &budget_request(r#"{"budget_duration": "1h"}"#),
        &fixture.budget(),
    )
    .unwrap()
    .expect("a duration alone creates a budget");
    assert_eq!(
        plan.data.get("budget_reset_at"),
        Some(&JsonData::String("2026-01-02T04:04:05".to_owned()))
    );
}

#[test]
fn an_explicit_reset_is_kept() {
    let fixture = ContextFixture::new();
    let plan = new_budget_request(
        &budget_request(r#"{"budget_duration": "1h", "budget_reset_at": "2026-02-03T04:05:06"}"#),
        &fixture.budget(),
    )
    .unwrap()
    .expect("the duration and reset create a budget");
    assert_eq!(
        plan.data.get("budget_reset_at"),
        Some(&JsonData::String("2026-02-03T04:05:06".to_owned()))
    );
}

#[test]
fn an_invalid_duration_is_a_bad_request_guard() {
    let fixture = ContextFixture::new();
    let error = new_budget_request(
        &budget_request(r#"{"budget_duration": "soon"}"#),
        &fixture.budget(),
    )
    .unwrap_err();
    let CustomerCreateError::Guard(ManagementGuardError::BudgetDuration { status, .. }) = error
    else {
        panic!("expected the duration guard");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn default_model_needs_a_configured_router_and_the_name_in_it() {
    let fixture = ContextFixture::new();
    let store = MemoryStore::keeping(customer("model-customer"));
    let cache = RecordingCache::default();
    let models = vec!["known-model".to_owned()];

    let no_router = create(
        &request(r#"{"user_id": "model-customer", "default_model": "known-model"}"#),
        &store,
        &cache,
        &fixture.context(None, &[]),
    )
    .await
    .unwrap_err();
    assert!(matches!(no_router, CustomerCreateError::NoRouter));

    let response = create(
        &request(r#"{"user_id": "model-customer", "default_model": "known-model"}"#),
        &store,
        &cache,
        &fixture.context(None, &models),
    )
    .await
    .unwrap();
    assert_eq!(response.user_id, "model-customer");
    assert_eq!(
        store.created().unwrap()["default_model"],
        JsonData::String("known-model".to_owned())
    );
}

#[tokio::test]
async fn an_unknown_default_model_names_the_configured_set() {
    let fixture = ContextFixture::new();
    let store = MemoryStore::keeping(customer("model-customer"));
    let cache = RecordingCache::default();
    let models = vec!["known-model".to_owned()];

    let error = create(
        &request(r#"{"user_id": "model-customer", "default_model": "other-model"}"#),
        &store,
        &cache,
        &fixture.context(None, &models),
    )
    .await
    .unwrap_err();
    let CustomerCreateError::UnknownDefaultModel { model, names } = error else {
        panic!("expected the unknown default model");
    };
    assert_eq!(model, "other-model");
    assert_eq!(names, models);
}

#[test]
fn unblock_message_joins_the_effect_and_the_enterprise_diagnostic() {
    assert_eq!(
        unblock_error_message(),
        format!(
            "Blocked user check was never set. This call has no effect.{}",
            CommonProxyErrors::MissingEnterprisePackageDocker.as_str()
        )
    );
}
