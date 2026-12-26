#![cfg(test)]

pub(crate) mod live;
pub(crate) mod postgres;
pub(crate) mod single;

use crate::user_bulk_update::store;
use betterlite_db::postgres_store::session::PostgresStore;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::user_update::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use tokio::task::yield_now;

use crate::key_create_caller::CreateCaller;
use crate::key_patch_fields::Row;
use crate::password_policy::bulk::Verdict;
use crate::password_policy::error::PasswordError;
use crate::proxy_request_contracts::ContractError;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_contracts::bulk_update::{
    BulkUpdateUserRequest, BulkUpdateUserResponse, UserUpdateResult,
};
use crate::user_update::effects::UserUpdateAudit;
use crate::user_update::error::UserUpdateError;
use crate::user_update::service::{UpdateCaller, UpdateSettings};

use crate::user_bulk_update::effects::{BulkEffects, SnapshotUser, result};
use crate::user_bulk_update::error::BulkError;
use crate::user_bulk_update::{BulkContext, bulk_user_update};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Normal,
    WriteFailure,
    CacheFailure,
    ResultFailure,
    RejectPassword,
    RowFailure,
    PreflightFailure,
    AuditFailure,
    BareModel,
    ConcurrentInsert,
}

pub(super) struct Backend {
    pub connected: bool,
    pub mode: Mode,
    pub count: usize,
    pub database: Option<PostgresStore>,
    pub active: AtomicUsize,
    pub maximum: AtomicUsize,
    pub patch: Mutex<Row>,
    pub audits: Mutex<Vec<UserUpdateAudit>>,
    pub attributions: Mutex<Vec<Option<String>>>,
    pub calls: Mutex<Vec<String>>,
}

impl Backend {
    pub(super) fn events(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    async fn persist_single(&self, request: &UpdateUserRequest, id: &str) -> Result<(), BulkError> {
        if let Some(database) = &self.database {
            let alias = request.fields.user_alias.as_deref();
            database
                .session()
                .await?
                .execute(
                    r#"UPDATE "LiteLLM_UserTable" SET "user_alias" = $1 WHERE "user_id" = $2"#,
                    &[&alias, &id],
                )
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl BulkEffects for Backend {
    fn database_connected(&self) -> bool {
        self.connected
    }

    async fn snapshot(&self) -> Result<Vec<SnapshotUser>, BulkError> {
        self.calls.lock().unwrap().push(String::from("snapshot"));
        if let Some(database) = &self.database {
            return store::snapshot(database).await;
        }
        Ok((0..self.count)
            .map(|index| SnapshotUser {
                user_id: format!("user-{index}"),
                user_email: Some(format!("user-{index}@example.com")),
            })
            .collect())
    }

    async fn write_all(&self, patch: &Row) -> Result<(), BulkError> {
        self.calls.lock().unwrap().push(String::from("write"));
        *self.patch.lock().unwrap() = patch.clone();
        if self.mode == Mode::WriteFailure {
            return Err(BulkError::ResponseShape);
        }
        if let Some(database) = &self.database {
            if self.mode == Mode::ConcurrentInsert {
                database
                    .session()
                    .await?
                    .execute(
                        r#"INSERT INTO "LiteLLM_UserTable" ("user_id") VALUES ('late')"#,
                        &[],
                    )
                    .await?;
            }
            store::update_all(database, &postgres::columns(patch)?, patch).await?;
        }
        Ok(())
    }

    async fn evict_user(&self, id: &str) -> Result<(), BulkError> {
        self.calls.lock().unwrap().push(format!("evict:{id}"));
        if self.mode == Mode::CacheFailure {
            return Err(BulkError::ResponseShape);
        }
        let active = self.active.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        self.maximum.fetch_max(active, Ordering::SeqCst);
        yield_now().await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }

    async fn preflight(&self, passwords: &[SecretString]) -> Result<Vec<Verdict>, BulkError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("preflight:{}", passwords.len()));
        if self.mode == Mode::PreflightFailure {
            return Err(BulkError::ResponseShape);
        }
        Ok(passwords
            .iter()
            .map(|password| Verdict {
                password: password.clone(),
                error: (self.mode == Mode::RejectPassword).then_some(PasswordError::Breached),
            })
            .collect())
    }

    async fn update_user(
        &self,
        request: &UpdateUserRequest,
        caller: &UpdateCaller<'_>,
        _settings: &UpdateSettings<'_>,
    ) -> Result<JsonData, BulkError> {
        assert!(caller.password_prevalidated);
        self.attributions
            .lock()
            .unwrap()
            .push(caller.changed_by.map(str::to_owned));
        let id = request.user_id.as_deref().unwrap_or("by-email");
        self.calls.lock().unwrap().push(format!("single:{id}"));
        if self.mode == Mode::RowFailure && id == "bad" {
            return Err(BulkError::User(UserUpdateError::http(403, "denied")));
        }
        if self.mode == Mode::BareModel {
            return Err(BulkError::User(UserUpdateError::Plain(String::from(
                "the inserted row cannot be audited",
            ))));
        }
        self.persist_single(request, id).await?;
        Ok(JsonData::Object(Row::from([
            (
                String::from("user_id"),
                JsonData::String(format!("resolved-{id}")),
            ),
            (
                String::from("user_email"),
                JsonData::String(String::from("stored@example.com")),
            ),
        ])))
    }

    fn schedule_audit(&self, audit: UserUpdateAudit) -> Result<(), BulkError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(String::from("audit"));
        if self.mode == Mode::AuditFailure {
            return Err(BulkError::ResponseShape);
        }
        self.audits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(audit);
        Ok(())
    }

    fn result(&self, user: &SnapshotUser, patch: &Row) -> Result<UserUpdateResult, BulkError> {
        if self.mode == Mode::ResultFailure && user.user_id == "user-1" {
            return Err(BulkError::ResponseShape);
        }
        Ok(result(user, patch))
    }
}

pub(super) struct Harness {
    pub backend: Backend,
    pub caller: CreateCaller,
    pub changed_by: Option<String>,
}

impl Harness {
    pub(super) fn new(count: usize) -> Self {
        let caller = CreateCaller {
            user_id: Some(String::from("admin")),
            user_role: Some(UserRole::ProxyAdmin),
            team_id: None,
            is_session_token: false,
            max_budget: None,
            user_max_budget: None,
            token: None,
            api_key: None,
            metadata: None,
            team_metadata: None,
            team_service_account: false,
        };
        Self {
            backend: Backend {
                connected: true,
                mode: Mode::Normal,
                count,
                database: None,
                active: AtomicUsize::new(0),
                maximum: AtomicUsize::new(0),
                patch: Mutex::new(Row::new()),
                audits: Mutex::new(Vec::new()),
                attributions: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            },
            caller,
            changed_by: None,
        }
    }

    pub(super) fn decode(text: &str) -> Result<BulkUpdateUserRequest, ContractError> {
        let value = serde_json::from_str(text)?;
        BulkUpdateUserRequest::from_value(&value)
    }

    pub(super) async fn run(&self, text: &str) -> Result<BulkUpdateUserResponse, BulkError> {
        let config = Settings::default();
        let reset = BudgetResetSettings::default();
        let zones = TimeZoneDatabase::none();
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .to_utc();
        let context = BulkContext {
            caller: UpdateCaller {
                caller: &self.caller,
                changed_by: self.changed_by.as_deref(),
                password_prevalidated: false,
            },
            settings: UpdateSettings {
                config: &config,
                budget_reset: &reset,
                now,
                database: &zones,
            },
            effects: &self.backend,
        };
        bulk_user_update(&Self::decode(text).unwrap(), &context).await
    }
}
