#![cfg(test)]

mod fixtures;
mod support;

use std::fs;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;

use self::fixtures::database::TestDatabase;
use self::support::{
    FailAt, FailingStore, MemoryStore, REGISTRY_KEY, RecordingCache, capture_warnings, customer,
    delete_request, existing, request,
};
use crate::customer_create::error::StoreError;

use super::error::{CustomerDeleteError, CustomerUpdateError};
use super::records::{DeleteCustomerRequest, UpdateCustomerRequest};
use super::service::{delete_customers, update_customer};
use super::store::PostgresCustomerUpdateStore;

const PERMISSION_BODY: &str = r#"{"user_id": "permission-customer", "max_budget": 5, "object_permission": {"mcp_servers": ["s"]}}"#;
const CUSTOMER_BODY: &str = r#"{"user_id": "budget-customer", "max_budget": 6}"#;

fn json_data(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the case value is JSON")
}

#[test]
fn update_requires_user_id() {
    let value: JsonValue = serde_json::from_str(r#"{"alias": "a"}"#).expect("the body is JSON");
    UpdateCustomerRequest::from_value(&value).expect_err("user_id is required");
}

#[test]
fn delete_requires_user_ids() {
    let value: JsonValue = serde_json::from_str(r#"{"user_id": "u"}"#).expect("the body is JSON");
    DeleteCustomerRequest::try_from(&value).expect_err("user_ids is required");
}

#[test]
fn defaults_keep_blocked_false_out_of_the_patch() {
    let decoded = request(r#"{"user_id": "u"}"#);
    assert!(!decoded.blocked);
    assert!(!decoded.blocked_supplied);
    let fields = decoded.retained_fields().unwrap();
    assert_eq!(fields.get("blocked"), None);
    assert_eq!(fields.len(), 1);
}

#[test]
fn value_filter_keeps_empty_strings_and_drops_zero() {
    let decoded = request(
        r#"{"user_id": "u", "alias": "", "budget_id": "", "default_model": "", "max_budget": 0, "blocked": false}"#,
    );
    let fields = decoded.retained_fields().unwrap();
    assert_eq!(fields.get("alias"), Some(&JsonData::String(String::new())));
    assert_eq!(
        fields.get("budget_id"),
        Some(&JsonData::String(String::new()))
    );
    assert_eq!(
        fields.get("default_model"),
        Some(&JsonData::String(String::new()))
    );
    assert_eq!(fields.get("max_budget"), None);
    assert_eq!(fields.get("blocked"), Some(&JsonData::Bool(false)));
}

#[test]
fn negative_budget_survives_the_filter() {
    let decoded = request(r#"{"user_id": "u", "max_budget": -5}"#);
    let fields = decoded.retained_fields().unwrap();
    assert_eq!(fields.get("max_budget"), Some(&json_data("-5.0")));
}

#[test]
fn permission_object_dumps_its_defaults() {
    let decoded = request(r#"{"user_id": "u", "object_permission": {}}"#);
    let fields = decoded.retained_fields().unwrap();
    let Some(JsonData::Object(permission)) = fields.get("object_permission") else {
        panic!("the permission is a JSON object");
    };
    assert_eq!(permission.len(), 12);
    assert_eq!(permission.get("mcp_servers"), Some(&JsonData::Null));
    assert_eq!(
        permission.get("mcp_tool_permissions"),
        Some(&JsonData::Null)
    );

    let null = request(r#"{"user_id": "u", "object_permission": null}"#);
    assert_eq!(
        null.retained_fields().unwrap().get("object_permission"),
        None
    );
}

#[tokio::test]
async fn update_missing_customer_writes_nothing() {
    let store = MemoryStore::new(None, Some(customer("ghost")));
    let cache = RecordingCache::new();
    let decoded =
        request(r#"{"user_id": "ghost", "alias": "a", "max_budget": 5, "object_permission": {}}"#);
    let error = update_customer(&decoded, &store, &cache, None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "End User Id=ghost does not exist in db");
    assert!(matches!(error, CustomerUpdateError::MissingCustomer { .. }));
    assert_eq!(store.calls(), vec!["find"]);
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn update_partitions_and_writes_in_order() {
    let store = MemoryStore::new(Some(existing(None)), Some(customer("patch")));
    let cache = RecordingCache::new();
    let decoded = request(
        r#"{"user_id": "patch", "alias": "a", "blocked": true, "max_budget": 7, "budget_id": "link-b", "allowed_model_region": "us", "default_model": "m", "object_permission": {"mcp_servers": ["s"]}}"#,
    );
    let response = update_customer(&decoded, &store, &cache, Some("caller"))
        .await
        .unwrap();
    assert_eq!(response.user_id, "patch");
    assert_eq!(
        store.calls(),
        vec!["find", "permission", "budget-create", "customer", "project"]
    );
    assert_created_budget(&store);
    assert_updated_customer(&store);
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:patch".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]]
    );
}

fn assert_created_budget(store: &MemoryStore) {
    let created = store
        .budget_created()
        .expect("the budget insert was recorded");
    assert_eq!(created.get("max_budget"), Some(&json_data("7.0")));
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String("caller".to_owned()))
    );
    assert_eq!(
        created.get("updated_by"),
        Some(&JsonData::String("caller".to_owned()))
    );
    assert_eq!(created.get("budget_id"), None);
}

fn assert_updated_customer(store: &MemoryStore) {
    let updated = store
        .customer_updated()
        .expect("the customer update was recorded");
    assert_eq!(
        updated.get("budget_id"),
        Some(&JsonData::String("budget-new".to_owned()))
    );
    assert_eq!(
        updated.get("alias"),
        Some(&JsonData::String("a".to_owned()))
    );
    assert_eq!(updated.get("blocked"), Some(&JsonData::Bool(true)));
    assert_eq!(
        updated.get("allowed_model_region"),
        Some(&JsonData::String("us".to_owned()))
    );
    assert_eq!(
        updated.get("default_model"),
        Some(&JsonData::String("m".to_owned()))
    );
    assert_eq!(updated.get("object_permission"), None);
    assert_eq!(
        updated.get("object_permission_id"),
        Some(&JsonData::String("permission-new".to_owned()))
    );
    assert_eq!(
        updated.get("user_id"),
        Some(&JsonData::String("patch".to_owned()))
    );
}

#[tokio::test]
async fn update_updates_the_old_budget_before_relinking() {
    let mut linked = existing(Some("old-budget"));
    linked.object_permission_id = Some("perm-old".to_owned());
    let store = MemoryStore::new(Some(linked), Some(customer("u")));
    let cache = RecordingCache::new();
    let decoded = request(
        r#"{"user_id": "u", "max_budget": 20, "budget_id": "new-link", "object_permission": {"mcp_servers": ["s"]}}"#,
    );
    update_customer(&decoded, &store, &cache, None)
        .await
        .unwrap();
    assert_eq!(
        store.calls(),
        vec!["find", "permission", "budget-update", "customer", "project"]
    );
    let (budget_id, data) = store
        .budget_updated()
        .expect("the budget update was recorded");
    assert_eq!(budget_id, "old-budget");
    assert_eq!(data.get("max_budget"), Some(&json_data("20.0")));
    assert_eq!(data.get("budget_id"), None);
    let updated = store
        .customer_updated()
        .expect("the customer update was recorded");
    assert_eq!(
        updated.get("budget_id"),
        Some(&JsonData::String("new-link".to_owned()))
    );
    assert_eq!(
        store.permission_seen().unwrap().0,
        Some("perm-old".to_owned())
    );
}

#[tokio::test]
async fn update_budget_actor_falls_back_to_the_proxy_admin() {
    let store = MemoryStore::new(Some(existing(None)), Some(customer("u")));
    let cache = RecordingCache::new();
    update_customer(
        &request(r#"{"user_id": "u", "max_budget": 3}"#),
        &store,
        &cache,
        None,
    )
    .await
    .unwrap();
    let created = store
        .budget_created()
        .expect("the budget insert was recorded");
    assert_eq!(
        created.get("created_by"),
        Some(&JsonData::String("default_user_id".to_owned()))
    );
    assert_eq!(
        created.get("updated_by"),
        Some(&JsonData::String("default_user_id".to_owned()))
    );
}

#[tokio::test]
async fn update_empty_user_id_stops_after_the_budget_write() {
    let store = MemoryStore::new(Some(existing(None)), Some(customer("")));
    let cache = RecordingCache::new();
    let decoded =
        request(r#"{"user_id": "", "max_budget": 5, "object_permission": {"mcp_servers": ["s"]}}"#);
    let error = update_customer(&decoded, &store, &cache, None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "user_id is required, passed user_id = ");
    assert_eq!(store.calls(), vec!["find", "permission", "budget-create"]);
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn missing_update_result() {
    let store = MemoryStore::new(Some(existing(None)), None);
    let cache = RecordingCache::new();
    let error = update_customer(
        &request(r#"{"user_id": "gone", "alias": "a"}"#),
        &store,
        &cache,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Failed updating customer data. User ID does not exist passed user_id=gone"
    );
    assert!(matches!(
        error,
        CustomerUpdateError::MissingUpdateResult { .. }
    ));
    assert_eq!(store.calls(), vec!["find", "permission", "customer"]);
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn residual_grant_warn() {
    let (log, _guard) = capture_warnings();
    let store = MemoryStore::new(Some(existing(None)), Some(customer("kept")));
    let cache = RecordingCache::new();
    let decoded =
        request(r#"{"user_id": "kept", "object_permission": {"mcp_servers": ["server-1"]}}"#);
    update_customer(&decoded, &store, &cache, None)
        .await
        .unwrap();
    let updated = store
        .customer_updated()
        .expect("the customer update was recorded");
    assert_eq!(updated.get("object_permission"), None);
    assert_eq!(
        updated.get("object_permission_id"),
        Some(&JsonData::String("permission-new".to_owned()))
    );
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(
        output.contains("object_permission still in update_end_user_table_data"),
        "the warning names the residual grant: {output}"
    );
}

#[tokio::test]
async fn update_permission_failure_stops_before_the_budget() {
    let mut store = MemoryStore::new(Some(existing(None)), Some(customer("u")));
    store.permission_fails = true;
    let cache = RecordingCache::new();
    let decoded = request(
        r#"{"user_id": "u", "max_budget": 5, "object_permission": {"mcp_servers": ["s"]}}"#,
    );
    let error = update_customer(&decoded, &store, &cache, None)
        .await
        .unwrap_err();
    assert!(matches!(error, CustomerUpdateError::Permission(_)));
    assert_eq!(store.calls(), vec!["find", "permission"]);
    assert!(store.budget_created().is_none());
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn update_eviction_failure_keeps_the_customer_write() {
    let store = MemoryStore::new(Some(existing(None)), Some(customer("u")));
    let cache = RecordingCache::failing();
    let error = update_customer(
        &request(r#"{"user_id": "u", "alias": "after"}"#),
        &store,
        &cache,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, CustomerUpdateError::Cache(_)));
    assert_eq!(store.calls(), vec!["find", "permission", "customer"]);
    assert!(store.customer_updated().is_some());
    assert_eq!(cache.take().len(), 1);
}

#[tokio::test]
async fn delete_empty_ids_is_a_value_error() {
    let store = MemoryStore::new(None, None);
    let cache = RecordingCache::new();
    let error = delete_customers(&delete_request(r#"{"user_ids": []}"#), &store, &cache)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "user_id is required, passed user_id = []"
    );
    assert!(store.calls().is_empty());
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn delete_missing_ids_delete_nothing() {
    let mut store = MemoryStore::new(None, None);
    store.existing_ids = vec!["kept".to_owned()];
    let cache = RecordingCache::new();
    let error = delete_customers(
        &delete_request(r#"{"user_ids": ["kept", "ghost"]}"#),
        &store,
        &cache,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "End User Id(s)=ghost do not exist in db");
    assert!(matches!(
        error,
        CustomerDeleteError::MissingCustomers { .. }
    ));
    assert_eq!(store.calls(), vec!["find-existing"]);
    assert_eq!(store.deleted(), None);
    assert!(cache.take().is_empty());
}

#[tokio::test]
async fn delete_keeps_duplicates_in_message_and_cache_keys() {
    let mut store = MemoryStore::new(None, None);
    store.existing_ids = vec!["dup".to_owned()];
    store.delete_count = 1;
    let cache = RecordingCache::new();
    let response = delete_customers(
        &delete_request(r#"{"user_ids": ["dup", "dup"]}"#),
        &store,
        &cache,
    )
    .await
    .unwrap();
    assert_eq!(response.deleted_customers, 1);
    assert_eq!(
        response.message,
        "Successfully deleted customers with ids: ['dup', 'dup']"
    );
    assert_eq!(
        store.deleted(),
        Some(vec!["dup".to_owned(), "dup".to_owned()])
    );
    assert_eq!(
        cache.take(),
        vec![vec![
            "end_user_id:dup".to_owned(),
            "end_user_id:dup".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]]
    );
}

#[tokio::test]
async fn delete_message_uses_python_repr_quotes() {
    let mut store = MemoryStore::new(None, None);
    store.existing_ids = vec!["a'b".to_owned()];
    let cache = RecordingCache::new();
    let response = delete_customers(&delete_request(r#"{"user_ids": ["a'b"]}"#), &store, &cache)
        .await
        .unwrap();
    assert_eq!(
        response.message,
        "Successfully deleted customers with ids: [\"a'b\"]"
    );
}

#[tokio::test]
async fn delete_eviction_failure_keeps_the_deletion() {
    let mut store = MemoryStore::new(None, None);
    store.existing_ids = vec!["gone".to_owned()];
    let cache = RecordingCache::failing();
    let error = delete_customers(&delete_request(r#"{"user_ids": ["gone"]}"#), &store, &cache)
        .await
        .unwrap_err();
    assert!(matches!(error, CustomerDeleteError::Cache(_)));
    assert_eq!(store.calls(), vec!["find-existing", "delete"]);
    assert_eq!(store.deleted(), Some(vec!["gone".to_owned()]));
    assert_eq!(cache.take().len(), 1);
}

#[tokio::test]
async fn postgres_patch_rows() {
    let database = TestDatabase::start().await;
    let store = PostgresCustomerUpdateStore::new(database.stores());
    patch_keeps_explicit_false_and_drops_zero(&database, &store).await;
    patch_keeps_an_omitted_blocked(&database, &store).await;
    patch_creates_the_negative_budget(&database, &store).await;
    patch_updates_the_linked_budget(&database, &store).await;
    delete_keeps_the_linked_rows(&database, &store).await;
    database.close().await;
}

// explicit false survives while max_budget=0 never reaches a budget row
async fn patch_keeps_explicit_false_and_drops_zero(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("patch-customer", true, Some("old"), (None, None))
        .await;
    let cache = RecordingCache::new();
    let response = update_customer(
        &request(
            r#"{"user_id": "patch-customer", "alias": "new", "blocked": false, "max_budget": 0}"#,
        ),
        store,
        &cache,
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.alias.as_deref(), Some("new"));
    assert!(!response.blocked.0);
    let row = database
        .end_user("patch-customer")
        .await
        .expect("the customer row is stored");
    assert_eq!(row["alias"], "new");
    assert_eq!(row["blocked"], false);
    assert_eq!(row["budget_id"], JsonValue::Null);
    assert_eq!(database.budget_count().await, 0);
    assert_eq!(cache.take().len(), 1);
}

// an omitted blocked leaves the stored true in place
async fn patch_keeps_an_omitted_blocked(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("omit-customer", true, None, (None, None))
        .await;
    let cache = RecordingCache::new();
    let response = update_customer(
        &request(r#"{"user_id": "omit-customer", "default_model": "m"}"#),
        store,
        &cache,
        None,
    )
    .await
    .unwrap();
    assert!(response.blocked.0);
    assert_eq!(
        database.end_user("omit-customer").await.unwrap()["blocked"],
        true
    );
    assert_eq!(cache.take().len(), 1);
}

// a negative budget creates the row with the proxy-admin actor
async fn patch_creates_the_negative_budget(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("negative-customer", false, None, (None, None))
        .await;
    let cache = RecordingCache::new();
    update_customer(
        &request(r#"{"user_id": "negative-customer", "max_budget": -5}"#),
        store,
        &cache,
        None,
    )
    .await
    .unwrap();
    let budget_id = database
        .customer_budget("negative-customer")
        .await
        .expect("the customer links a budget");
    let budget = database
        .budget(&budget_id)
        .await
        .expect("the budget row is stored");
    assert_eq!(budget["max_budget"].as_f64(), Some(-5.0_f64));
    assert_eq!(
        database.budget_actor(&budget_id).await,
        ("default_user_id".to_owned(), "default_user_id".to_owned())
    );
    assert_eq!(cache.take().len(), 1);
}

// budget_id plus max_budget updates the linked budget and relinks the customer
async fn patch_updates_the_linked_budget(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database.seed_budget("old-budget", 10.0).await;
    database.seed_budget("target-budget", 25.0).await;
    database
        .seed_customer("relink-customer", false, None, (Some("old-budget"), None))
        .await;
    let cache = RecordingCache::new();
    let response = update_customer(
        &request(
            r#"{"user_id": "relink-customer", "budget_id": "target-budget", "max_budget": 20}"#,
        ),
        store,
        &cache,
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.budget_id.as_deref(), Some("target-budget"));
    assert_eq!(
        database.customer_budget("relink-customer").await.as_deref(),
        Some("target-budget")
    );
    assert_eq!(
        database.budget("old-budget").await.unwrap()["max_budget"].as_f64(),
        Some(20.0_f64)
    );
    assert_eq!(
        database.budget("target-budget").await.unwrap()["max_budget"].as_f64(),
        Some(25.0_f64)
    );
    assert_eq!(cache.take().len(), 1);
}

// deletion leaves the linked budget and permission rows in place
async fn delete_keeps_the_linked_rows(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database.seed_budget("kept-budget", 4.0).await;
    database.seed_permission("kept-permission").await;
    database
        .seed_customer(
            "delete-customer",
            false,
            None,
            (Some("kept-budget"), Some("kept-permission")),
        )
        .await;
    let cache = RecordingCache::new();
    let deleted = delete_customers(
        &delete_request(r#"{"user_ids": ["delete-customer"]}"#),
        store,
        &cache,
    )
    .await
    .unwrap();
    assert_eq!(deleted.deleted_customers, 1);
    assert_eq!(
        deleted.message,
        "Successfully deleted customers with ids: ['delete-customer']"
    );
    assert_eq!(database.end_user("delete-customer").await, None);
    assert!(database.budget("kept-budget").await.is_some());
    assert!(database.permission("kept-permission").await.is_some());
    assert_eq!(cache.take().len(), 1);
}

#[tokio::test]
async fn postgres_patch_failures() {
    let database = TestDatabase::start().await;
    let store = PostgresCustomerUpdateStore::new(database.stores());
    permission_failure_keeps_the_permission_row(&database, &store).await;
    customer_failure_keeps_the_created_budget(&database, &store).await;
    grant_projection_failure_follows_the_write(&database, &store).await;
    postgres_update_eviction_keeps_the_row(&database, &store).await;
    postgres_delete_eviction_keeps_the_delete(&database, &store).await;
    database.close().await;
}

// a failed budget write keeps the permission row the earlier step committed
async fn permission_failure_keeps_the_permission_row(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("permission-customer", false, None, (None, None))
        .await;
    let permissions_before = database.permission_count().await;
    let permission_error = failing_update(store, PERMISSION_BODY, FailAt::BudgetCreate).await;
    assert!(matches!(permission_error, CustomerUpdateError::Store(_)));
    assert_eq!(
        database.permission_count().await,
        permissions_before.saturating_add(1)
    );
    let row = database
        .end_user("permission-customer")
        .await
        .expect("the customer row is stored");
    assert_eq!(row["object_permission_id"], JsonValue::Null);
    assert_eq!(database.customer_budget("permission-customer").await, None);
}

// a failed row write keeps the budget row the earlier step committed
async fn customer_failure_keeps_the_created_budget(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("budget-customer", false, None, (None, None))
        .await;
    let customer_error = failing_update(store, CUSTOMER_BODY, FailAt::CustomerUpdate).await;
    assert!(matches!(customer_error, CustomerUpdateError::Store(_)));
    let budget_ids = database.budget_ids().await;
    assert_eq!(budget_ids.len(), 1);
    let created = budget_ids.first().expect("the budget write committed");
    assert_eq!(
        database.budget_actor(created.as_str()).await,
        ("default_user_id".to_owned(), "default_user_id".to_owned())
    );
    assert_eq!(database.customer_budget("budget-customer").await, None);
}

async fn failing_update(
    store: &PostgresCustomerUpdateStore,
    body: &str,
    fail_at: FailAt,
) -> CustomerUpdateError {
    let failing = FailingStore::new(store, fail_at);
    let cache = RecordingCache::new();
    update_customer(&request(body), &failing, &cache, None)
        .await
        .unwrap_err()
}

// a permission update stores the null tool map as the JSON string "null", so the projection fails after the write and eviction
async fn grant_projection_failure_follows_the_write(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("grant-customer", false, None, (None, None))
        .await;
    let grant_cache = RecordingCache::new();
    let error = update_customer(
        &request(r#"{"user_id": "grant-customer", "object_permission": {"mcp_servers": ["s"]}}"#),
        store,
        &grant_cache,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        CustomerUpdateError::Store(StoreError::Row(_))
    ));
    let row = database
        .end_user("grant-customer")
        .await
        .expect("the customer row is stored");
    let permission_id = row["object_permission_id"]
        .as_str()
        .expect("the customer links the new permission row")
        .to_owned();
    assert_eq!(
        database.permission(&permission_id).await.unwrap()["mcp_tool_permissions"],
        JsonValue::String("null".to_owned())
    );
    assert_eq!(grant_cache.take().len(), 1);
}

// a failed update eviction keeps the customer row write
async fn postgres_update_eviction_keeps_the_row(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database
        .seed_customer("evict-customer", false, Some("before"), (None, None))
        .await;
    let failing_cache = RecordingCache::failing();
    let update_error = update_customer(
        &request(r#"{"user_id": "evict-customer", "alias": "after"}"#),
        store,
        &failing_cache,
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(update_error, CustomerUpdateError::Cache(_)));
    let row = database
        .end_user("evict-customer")
        .await
        .expect("the customer row is stored");
    assert_eq!(row["alias"], "after");
    assert_eq!(failing_cache.take().len(), 1);
}

// a failed delete eviction keeps the committed deletion
async fn postgres_delete_eviction_keeps_the_delete(
    database: &TestDatabase,
    store: &PostgresCustomerUpdateStore,
) {
    database.seed_budget("kept-budget", 4.0).await;
    database
        .seed_customer("deleted-customer", false, None, (Some("kept-budget"), None))
        .await;
    let failing_cache = RecordingCache::failing();
    let delete_error = delete_customers(
        &delete_request(r#"{"user_ids": ["deleted-customer"]}"#),
        store,
        &failing_cache,
    )
    .await
    .unwrap_err();
    assert_eq!(database.end_user("deleted-customer").await, None);
    assert!(database.budget("kept-budget").await.is_some());
    assert!(matches!(delete_error, CustomerDeleteError::Cache(_)));
    assert_eq!(
        failing_cache.take(),
        vec![vec![
            "end_user_id:deleted-customer".to_owned(),
            REGISTRY_KEY.to_owned(),
        ]]
    );
}
