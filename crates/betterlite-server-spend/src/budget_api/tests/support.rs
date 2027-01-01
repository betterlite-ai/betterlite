use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::caller_identity::PROXY_ADMIN_ROLE;
use betterlite_server_management::proxy_request_contracts::budget::{
    BudgetDeleteRequest, BudgetNewRequest,
};
use chrono::{DateTime, TimeZone as _, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use tokio_postgres::NoTls;

use crate::budget_api::caller::Caller;
use crate::budget_api::error::BudgetApiError;
use crate::budget_api::postgres::PostgresBudgetStore;
use crate::budget_api::row::BudgetRow;
use crate::budget_api::service::BudgetContext;
use crate::budget_api::store::{BudgetStore, BudgetStoreError};
use crate::budget_api::values::{BudgetResetClock, ValuesMode};

pub(crate) const ADMIN_VIEWER_ROLE: &str = "proxy_admin_viewer";
pub(crate) const INTERNAL_USER_ROLE: &str = "internal_user";
pub(crate) const ADMIN_USER: &str = "admin-user";

pub(crate) fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 0, 30, 0).unwrap()
}

pub(crate) struct TestClock {
    now: DateTime<Utc>,
    settings: BudgetResetSettings,
    database: TimeZoneDatabase,
}

impl TestClock {
    pub(crate) fn new() -> Self {
        Self {
            now: fixed_now(),
            settings: BudgetResetSettings::default(),
            database: TimeZoneDatabase::none(),
        }
    }

    pub(crate) fn clock(&self) -> BudgetResetClock<'_> {
        BudgetResetClock {
            now: self.now,
            settings: &self.settings,
            database: &self.database,
        }
    }
}

pub(crate) fn caller(role: &str) -> Caller {
    Caller {
        user_id: Some(String::from(ADMIN_USER)),
        user_role: Some(role.to_owned()),
        admin_view: matches!(role, PROXY_ADMIN_ROLE | ADMIN_VIEWER_ROLE),
    }
}

pub(crate) fn row(budget_id: &str) -> BudgetRow {
    BudgetRow {
        budget_id: Some(budget_id.to_owned()),
        max_budget: None,
        soft_budget: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        model_max_budget: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_models: Some(Vec::new()),
        temp_budget_increase: None,
        temp_budget_expiry: None,
        created_at: String::from("2030-01-01T00:00:00Z"),
        created_by: String::from("seed"),
        updated_at: String::from("2030-01-01T00:00:00Z"),
        updated_by: String::from("seed"),
        organization: None,
        projects: None,
        keys: None,
        end_users: None,
        tags: None,
        model_access_groups: None,
        team_membership: None,
        organization_membership: None,
    }
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn values(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn request(text: &str) -> BudgetNewRequest {
    BudgetNewRequest::from_value(&json_value(text)).unwrap()
}

pub(crate) fn delete_request(text: &str) -> BudgetDeleteRequest {
    BudgetDeleteRequest::from_value(&json_value(text)).unwrap()
}

#[derive(Deserialize)]
struct DetailBody {
    detail: DetailText,
}

#[derive(Deserialize)]
struct DetailText {
    error: String,
}

pub(crate) async fn failure(error: BudgetApiError) -> (StatusCode, String) {
    let response = error.into_response();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

pub(crate) fn rejection_text(body: &str) -> String {
    let envelope: DetailBody = serde_json::from_str(body).unwrap();
    envelope.detail.error
}

pub(crate) fn serialized<T>(value: &T) -> JsonData
where
    T: Serialize,
{
    json(&serde_json::to_string(value).unwrap())
}

pub(crate) fn internal_error_body() -> &'static str {
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
}

#[derive(Default)]
struct FakeState {
    created: Vec<BTreeMap<String, JsonData>>,
    updated: Vec<(String, BTreeMap<String, JsonData>)>,
    deleted: Vec<String>,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum CreateFailure {
    #[default]
    None,
    Duplicate,
    Database,
}

#[derive(Default)]
pub(crate) struct FakeStore {
    state: Mutex<FakeState>,
    pub(crate) row: Option<BudgetRow>,
    pub(crate) found: Vec<BudgetRow>,
    pub(crate) create_failure: CreateFailure,
    pub(crate) missing: bool,
}

impl FakeStore {
    #[must_use]
    pub(crate) fn returning(mut self, row: BudgetRow) -> Self {
        self.row = Some(row);
        self
    }

    #[must_use]
    pub(crate) fn finding(mut self, found: Vec<BudgetRow>) -> Self {
        self.found = found;
        self
    }

    #[must_use]
    pub(crate) fn failing(mut self, create_failure: CreateFailure) -> Self {
        self.create_failure = create_failure;
        self
    }

    #[must_use]
    pub(crate) fn missing(mut self, missing: bool) -> Self {
        self.missing = missing;
        self
    }

    pub(crate) fn created(&self) -> Vec<BTreeMap<String, JsonData>> {
        self.state.lock().unwrap().created.clone()
    }

    pub(crate) fn updated(&self) -> Vec<(String, BTreeMap<String, JsonData>)> {
        self.state.lock().unwrap().updated.clone()
    }

    pub(crate) fn deleted(&self) -> Vec<String> {
        self.state.lock().unwrap().deleted.clone()
    }

    fn recorded(&self) -> Option<BudgetRow> {
        if self.missing {
            return None;
        }
        self.row.clone()
    }

    fn recorded_after<F>(&self, record: F) -> Option<BudgetRow>
    where
        F: FnOnce(&mut FakeState),
    {
        record(&mut self.state.lock().unwrap());
        self.recorded()
    }
}

#[async_trait]
impl BudgetStore for FakeStore {
    async fn create(
        &self,
        values: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRow, BudgetStoreError> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .created
            .push(values);
        match self.create_failure {
            CreateFailure::None => self.row.clone().ok_or(BudgetStoreError::MissingRow),
            CreateFailure::Duplicate => Err(BudgetStoreError::Duplicate),
            CreateFailure::Database => Err(BudgetStoreError::Database(TableError::MissingRow)),
        }
    }

    async fn update(
        &self,
        budget_id: &str,
        values: BTreeMap<String, JsonData>,
    ) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(self.recorded_after(|state| state.updated.push((budget_id.to_owned(), values))))
    }

    async fn find_one(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        let found = self
            .found
            .iter()
            .find(|row| row.budget_id.as_deref() == Some(budget_id));
        Ok(found.cloned())
    }

    async fn find_many(&self, budget_ids: &[String]) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        let mut seen = Vec::new();
        let mut rows = Vec::new();
        for row in &self.found {
            let Some(id) = row.budget_id.as_ref() else {
                continue;
            };
            if budget_ids.contains(id) && !seen.contains(id) {
                seen.push(id.clone());
                rows.push(row.clone());
            }
        }
        Ok(rows)
    }

    async fn list(&self) -> Result<Vec<BudgetRow>, BudgetStoreError> {
        Ok(self.found.clone())
    }

    async fn delete(&self, budget_id: &str) -> Result<Option<BudgetRow>, BudgetStoreError> {
        Ok(self.recorded_after(|state| state.deleted.push(budget_id.to_owned())))
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    pub(crate) store: Arc<PostgresStore>,
    fixture: PostgresFixture,
}

impl Database {
    pub(crate) async fn provision() -> Self {
        let url = Environment::parse_from(["budget-api-postgres-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let target = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(target, NoTls))
            .max_size(2)
            .build()
            .expect("the database pool");
        Self {
            store: Arc::new(PostgresStore { pool: Some(pool) }),
            fixture,
        }
    }

    pub(crate) async fn execute(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    // the jsonb type PostgreSQL actually stores, to prove a mapping was written as an object and not as its text
    pub(crate) async fn model_max_budget_type(&self, budget_id: &str) -> String {
        let client = self.store.session().await.unwrap();
        let row = client
            .query_one(
                "SELECT jsonb_typeof(\"model_max_budget\")::text FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = $1",
                &[&budget_id],
            )
            .await
            .unwrap();
        row.get(0)
    }

    pub(crate) async fn close(self) {
        let Self { store, fixture } = self;
        if let Some(pool) = store.pool.as_ref() {
            pool.close();
        }
        fixture.close_async().await.unwrap();
    }
}

// One provisioned database with the postgres store and the admin caller the routes use.
pub(crate) struct PostgresCase {
    pub(crate) database: Database,
    pub(crate) store: PostgresBudgetStore,
    pub(crate) clock: TestClock,
    admin: Caller,
}

impl PostgresCase {
    pub(crate) async fn provision() -> Self {
        let database = Database::provision().await;
        let store = PostgresBudgetStore {
            stores: RoutedStores::writer_only(Arc::clone(&database.store)),
        };
        Self {
            database,
            store,
            clock: TestClock::new(),
            admin: caller(PROXY_ADMIN_ROLE),
        }
    }

    pub(crate) fn context(&self) -> BudgetContext<'_> {
        BudgetContext {
            store: Some(&self.store),
            caller: &self.admin,
        }
    }

    pub(crate) async fn close(self) {
        self.database.close().await;
    }
}

pub(crate) async fn create_budget(case: &PostgresCase, body: &str) {
    case.context()
        .write(ValuesMode::Create, request(body), &case.clock.clock())
        .await
        .unwrap();
}
