use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use chrono::{DateTime, TimeZone as _, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::customer_create::budget::BudgetContext;
use crate::customer_create::cache::EndUserCacheEviction;
use crate::customer_create::error::{CacheEvictionError, CustomerCreateError, StoreError};
use crate::customer_create::rows::CustomerResponse;
use crate::customer_create::service::{CreateContext, RouterModels, create_customer};
use crate::customer_create::store::CustomerStore;
use crate::object_permissions::error::ObjectPermissionError;
use crate::proxy_request_contracts::customer::NewCustomerRequest;

pub(crate) const REGISTRY_KEY: &str = "end_user_restricted_registry";

pub(crate) struct ContextFixture {
    settings: BudgetResetSettings,
    timezone: TimeZoneDatabase,
}

impl ContextFixture {
    pub(crate) fn new() -> Self {
        Self {
            settings: BudgetResetSettings::default(),
            timezone: TimeZoneDatabase::from_env(),
        }
    }

    pub(crate) fn context<'fixture>(
        &'fixture self,
        caller_id: Option<&'fixture str>,
        models: &'fixture [String],
    ) -> CreateContext<'fixture> {
        CreateContext {
            caller_id,
            router: RouterModels {
                configured: !models.is_empty(),
                names: models,
            },
            budget: self.budget(),
        }
    }

    pub(crate) fn budget(&self) -> BudgetContext<'_> {
        BudgetContext {
            settings: &self.settings,
            timezone: &self.timezone,
            now: fixed_now(),
        }
    }
}

pub(crate) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).single().unwrap()
}

pub(crate) fn request(text: &str) -> NewCustomerRequest {
    let value: JsonValue = serde_json::from_str(text).unwrap();
    NewCustomerRequest::from_value(&value).unwrap()
}

pub(crate) async fn create(
    request: &NewCustomerRequest,
    store: &dyn CustomerStore,
    cache: &dyn EndUserCacheEviction,
    caller_id: Option<&str>,
    models: &[String],
    fixture: &ContextFixture,
) -> Result<CustomerResponse, CustomerCreateError> {
    create_customer(request, store, cache, &fixture.context(caller_id, models)).await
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

pub(crate) fn blocked_customer(user_id: &str) -> LiteLLMEndUserTable {
    let mut row = serde_json::to_value(customer(user_id)).expect("the customer row encodes");
    row["blocked"] = serde_json::json!(true);
    serde_json::from_value(row).expect("the blocked row decodes")
}

#[derive(Default)]
pub(crate) struct RecordingCache {
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingCache {
    pub(crate) fn take(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.calls.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[async_trait]
impl EndUserCacheEviction for RecordingCache {
    async fn evict(&self, keys: &[String]) -> Result<(), CacheEvictionError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(keys.to_vec());
        Ok(())
    }
}

pub(crate) struct FailingCache;

#[async_trait]
impl EndUserCacheEviction for FailingCache {
    async fn evict(&self, _keys: &[String]) -> Result<(), CacheEvictionError> {
        Err(CacheEvictionError {
            message: "the cache is unavailable".to_owned(),
        })
    }
}

pub(crate) struct MemoryStore {
    response: CustomerResponse,
    created: Mutex<Option<BTreeMap<String, JsonData>>>,
    permission_seen: Mutex<Option<JsonData>>,
}

impl MemoryStore {
    pub(crate) fn keeping(response: CustomerResponse) -> Self {
        Self {
            response,
            created: Mutex::new(None),
            permission_seen: Mutex::new(None),
        }
    }

    pub(crate) fn created(&self) -> Option<BTreeMap<String, JsonData>> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn permission_seen(&self) -> Option<JsonData> {
        self.permission_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CustomerStore for MemoryStore {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        Ok(blocked_customer(user_id))
    }

    async fn create_budget(&self, _data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        Ok("budget-new".to_owned())
    }

    async fn create_end_user(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        *self.created.lock().unwrap_or_else(PoisonError::into_inner) = Some(data);
        Ok(self.response.clone())
    }

    async fn set_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        let permission = data.get("object_permission").cloned();
        *self
            .permission_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = permission;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailAt {
    SecondUpsert,
    CreateBudget,
    CreateEndUser,
}

impl FailAt {
    const fn message(self) -> &'static str {
        match self {
            Self::SecondUpsert => "the second block upsert failed",
            Self::CreateBudget => "the budget insert failed",
            Self::CreateEndUser => "the customer insert failed",
        }
    }
}

pub(crate) struct FailingStore<'store> {
    pub(crate) inner: &'store dyn CustomerStore,
    pub(crate) fail_at: FailAt,
    pub(crate) calls: AtomicUsize,
}

impl<'store> FailingStore<'store> {
    pub(crate) fn new(inner: &'store dyn CustomerStore, fail_at: FailAt) -> Self {
        Self {
            inner,
            fail_at,
            calls: AtomicUsize::new(0),
        }
    }

    fn armed(&self, at: FailAt) -> Result<(), StoreError> {
        if self.fail_at != at {
            return Ok(());
        }
        let message = at.message().to_owned();
        Err(StoreError::Unavailable { message })
    }
}

#[async_trait]
impl CustomerStore for FailingStore<'_> {
    async fn upsert_blocked(&self, user_id: &str) -> Result<LiteLLMEndUserTable, StoreError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 2 {
            self.armed(FailAt::SecondUpsert)?;
        }
        self.inner.upsert_blocked(user_id).await
    }

    async fn create_budget(&self, data: BTreeMap<String, JsonData>) -> Result<String, StoreError> {
        self.armed(FailAt::CreateBudget)?;
        self.inner.create_budget(data).await
    }

    async fn create_end_user(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<CustomerResponse, StoreError> {
        self.armed(FailAt::CreateEndUser)?;
        self.inner.create_end_user(data).await
    }

    async fn set_object_permission(
        &self,
        data: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), ObjectPermissionError> {
        self.inner.set_object_permission(data).await
    }
}

pub(crate) fn capture_warnings() -> (NamedTempFile, DefaultGuard) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(std::sync::Arc::new(log.reopen().unwrap()))
        .finish();
    (log, set_default(subscriber))
}
