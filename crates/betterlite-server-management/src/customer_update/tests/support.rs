use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::customer_create::cache::EndUserCacheEviction;
use crate::customer_create::error::{CacheEvictionError, StoreError};
use crate::customer_create::permissions::{ObjectPermissionUpdates, apply_customer_permission};
use crate::customer_create::rows::CustomerResponse;
use crate::customer_update::records::{DeleteCustomerRequest, UpdateCustomerRequest};
use crate::customer_update::store::{CustomerUpdateStore, ExistingCustomer};
use crate::object_permissions::error::ObjectPermissionError;

pub(crate) const REGISTRY_KEY: &str = "end_user_restricted_registry";

type JsonRow = BTreeMap<String, JsonData>;

pub(crate) struct RecordingCache {
    calls: Mutex<Vec<Vec<String>>>,
    fails: bool,
}

impl RecordingCache {
    pub(crate) fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fails: false,
        }
    }

    pub(crate) fn failing() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fails: true,
        }
    }

    pub(crate) fn take(&self) -> Vec<Vec<String>> {
        mem::take(&mut self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl EndUserCacheEviction for RecordingCache {
    async fn evict(&self, keys: &[String]) -> Result<(), CacheEvictionError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(keys.to_vec());
        if self.fails {
            return Err(CacheEvictionError {
                message: "the cache is unavailable".to_owned(),
            });
        }
        Ok(())
    }
}

// The canned permission answer both memory-store tests share: the row id the helper links.
struct FixedPermission;

#[async_trait]
impl ObjectPermissionUpdates for FixedPermission {
    async fn update_object_permission(
        &self,
        data: &mut JsonRow,
        _existing_object_permission_id: Option<&str>,
    ) -> Result<Option<String>, ObjectPermissionError> {
        data.remove("object_permission");
        Ok(Some("permission-new".to_owned()))
    }
}

pub(crate) struct MemoryStore {
    pub(crate) existing: Mutex<Option<ExistingCustomer>>,
    pub(crate) result: Mutex<Option<CustomerResponse>>,
    pub(crate) calls: Mutex<Vec<&'static str>>,
    pub(crate) budget_created: Mutex<Option<BTreeMap<String, JsonData>>>,
    pub(crate) budget_updated: Mutex<Option<(String, BTreeMap<String, JsonData>)>>,
    pub(crate) customer_updated: Mutex<Option<BTreeMap<String, JsonData>>>,
    pub(crate) permission_seen: Mutex<Option<(Option<String>, JsonData)>>,
    pub(crate) permission_fails: bool,
    pub(crate) existing_ids: Vec<String>,
    pub(crate) delete_count: usize,
    pub(crate) deleted: Mutex<Option<Vec<String>>>,
}

impl MemoryStore {
    pub(crate) fn new(
        existing: Option<ExistingCustomer>,
        result: Option<CustomerResponse>,
    ) -> Self {
        Self {
            existing: Mutex::new(existing),
            result: Mutex::new(result),
            calls: Mutex::new(Vec::new()),
            budget_created: Mutex::new(None),
            budget_updated: Mutex::new(None),
            customer_updated: Mutex::new(None),
            permission_seen: Mutex::new(None),
            permission_fails: false,
            existing_ids: Vec::new(),
            delete_count: 1,
            deleted: Mutex::new(None),
        }
    }

    fn note(&self, call: &'static str) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn remember<T>(&self, call: &'static str, cell: &Mutex<Option<T>>, value: T) {
        self.note(call);
        *cell.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    fn snapshot<T: Clone>(cell: &Mutex<Option<T>>) -> Option<T> {
        cell.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn recorded_find(&self) -> Result<Option<ExistingCustomer>, StoreError> {
        self.note("find");
        Ok(Self::snapshot(&self.existing))
    }

    fn recorded_project(&self) -> Result<CustomerResponse, StoreError> {
        self.note("project");
        Self::snapshot(&self.result).ok_or(StoreError::MissingRow)
    }

    fn recorded_create_budget(&self, data: JsonRow) -> Result<String, StoreError> {
        self.remember("budget-create", &self.budget_created, data);
        Ok("budget-new".to_owned())
    }

    fn recorded_update_budget(&self, update: (String, JsonRow)) -> Result<(), StoreError> {
        self.remember("budget-update", &self.budget_updated, update);
        Ok(())
    }

    fn recorded_update_customer(&self, data: JsonRow) -> Result<Option<()>, StoreError> {
        self.remember("customer", &self.customer_updated, data);
        Ok(Self::snapshot(&self.result).map(|_response| ()))
    }

    fn recorded_delete(&self, user_ids: &[String]) -> Result<usize, StoreError> {
        self.remember("delete", &self.deleted, user_ids.to_vec());
        Ok(self.delete_count)
    }

    fn recorded_existing_ids(&self) -> Result<Vec<String>, StoreError> {
        self.note("find-existing");
        Ok(self.existing_ids.clone())
    }

    pub(crate) fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn budget_created(&self) -> Option<BTreeMap<String, JsonData>> {
        self.budget_created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn budget_updated(&self) -> Option<(String, BTreeMap<String, JsonData>)> {
        self.budget_updated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn customer_updated(&self) -> Option<BTreeMap<String, JsonData>> {
        self.customer_updated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn permission_seen(&self) -> Option<(Option<String>, JsonData)> {
        self.permission_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn deleted(&self) -> Option<Vec<String>> {
        self.deleted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CustomerUpdateStore for MemoryStore {
    async fn find_customer(&self, _user_id: &str) -> Result<Option<ExistingCustomer>, StoreError> {
        self.recorded_find()
    }

    async fn apply_object_permission(
        &self,
        data: &mut JsonRow,
        existing: Option<&str>,
        target: &mut JsonRow,
    ) -> Result<(), ObjectPermissionError> {
        self.note("permission");
        *self
            .permission_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = data
            .get("object_permission")
            .cloned()
            .map(|value| (existing.map(str::to_owned), value));
        if self.permission_fails {
            return Err(ObjectPermissionError::MissingObjectPermissionId);
        }
        apply_customer_permission(data, existing, target, &FixedPermission).await
    }

    async fn create_budget(&self, data: JsonRow) -> Result<String, StoreError> {
        self.recorded_create_budget(data)
    }

    async fn update_budget(&self, budget_id: &str, data: JsonRow) -> Result<(), StoreError> {
        self.recorded_update_budget((budget_id.to_owned(), data))
    }

    async fn update_customer(
        &self,
        _user_id: &str,
        data: JsonRow,
    ) -> Result<Option<()>, StoreError> {
        self.recorded_update_customer(data)
    }

    async fn project_customer(&self, _user_id: &str) -> Result<CustomerResponse, StoreError> {
        self.recorded_project()
    }

    async fn find_existing_ids(&self, _user_ids: &[String]) -> Result<Vec<String>, StoreError> {
        self.recorded_existing_ids()
    }

    async fn delete_customers(&self, user_ids: &[String]) -> Result<usize, StoreError> {
        self.recorded_delete(user_ids)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailAt {
    BudgetCreate,
    CustomerUpdate,
}

pub(crate) struct FailingStore<'store> {
    pub(crate) inner: &'store dyn CustomerUpdateStore,
    pub(crate) fail_at: FailAt,
}

impl<'store> FailingStore<'store> {
    pub(crate) fn new(inner: &'store dyn CustomerUpdateStore, fail_at: FailAt) -> Self {
        Self { inner, fail_at }
    }

    fn armed(&self, at: FailAt) -> Result<&dyn CustomerUpdateStore, StoreError> {
        if self.fail_at != at {
            return Ok(self.inner);
        }
        Err(StoreError::Unavailable {
            message: "the injected write failed".to_owned(),
        })
    }
}

#[async_trait]
impl CustomerUpdateStore for FailingStore<'_> {
    async fn find_customer(&self, user_id: &str) -> Result<Option<ExistingCustomer>, StoreError> {
        self.inner.find_customer(user_id).await
    }

    async fn apply_object_permission(
        &self,
        data: &mut JsonRow,
        existing: Option<&str>,
        target: &mut JsonRow,
    ) -> Result<(), ObjectPermissionError> {
        self.inner
            .apply_object_permission(data, existing, target)
            .await
    }

    async fn create_budget(&self, data: JsonRow) -> Result<String, StoreError> {
        self.armed(FailAt::BudgetCreate)?.create_budget(data).await
    }

    async fn update_budget(&self, budget_id: &str, data: JsonRow) -> Result<(), StoreError> {
        self.inner.update_budget(budget_id, data).await
    }

    async fn update_customer(
        &self,
        user_id: &str,
        data: JsonRow,
    ) -> Result<Option<()>, StoreError> {
        self.armed(FailAt::CustomerUpdate)?
            .update_customer(user_id, data)
            .await
    }

    async fn project_customer(&self, user_id: &str) -> Result<CustomerResponse, StoreError> {
        self.inner.project_customer(user_id).await
    }

    async fn find_existing_ids(&self, user_ids: &[String]) -> Result<Vec<String>, StoreError> {
        self.inner.find_existing_ids(user_ids).await
    }

    async fn delete_customers(&self, user_ids: &[String]) -> Result<usize, StoreError> {
        self.inner.delete_customers(user_ids).await
    }
}

pub(crate) fn request(text: &str) -> UpdateCustomerRequest {
    let value: JsonValue = serde_json::from_str(text).expect("the request is JSON");
    UpdateCustomerRequest::from_value(&value).expect("the update request decodes")
}

pub(crate) fn delete_request(text: &str) -> DeleteCustomerRequest {
    let value: JsonValue = serde_json::from_str(text).expect("the request is JSON");
    DeleteCustomerRequest::try_from(&value).expect("the delete request decodes")
}

pub(crate) fn existing(budget_id: Option<&str>) -> ExistingCustomer {
    ExistingCustomer {
        budget_id: budget_id.map(str::to_owned),
        object_permission_id: None,
    }
}

pub(crate) fn customer(user_id: &str) -> CustomerResponse {
    CustomerResponse {
        user_id: user_id.to_owned(),
        blocked: PydanticBool(false),
        alias: None,
        spend: Decimal::ZERO,
        allowed_model_region: None,
        default_model: None,
        budget_id: None,
        litellm_budget_table: None,
        object_permission_id: None,
        object_permission: None,
    }
}

pub(crate) fn capture_warnings() -> (NamedTempFile, DefaultGuard) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    (log, set_default(subscriber))
}
