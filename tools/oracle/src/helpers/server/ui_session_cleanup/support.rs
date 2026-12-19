use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_delete::error::KeyDeleteError;
use betterlite_server_management::proxy_request_contracts::key::KeyRequest;
use betterlite_server_management::ui_session_cleanup::error::{
    CleanupLockError, ExpiredRowsError, HookError, SessionDeletionError,
};
use betterlite_server_management::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, DeletedKeyHookCall, ExpiredSessionKeyRows, SessionCleanupLock,
    SessionDeletion, VerificationTokenDeleter,
};
use chrono::{DateTime, Utc};
use serde_json::json;

use super::{DeleteFailure, HookFailure, LockMode, RowInput};

#[derive(Default)]
pub(super) struct Record {
    pub(super) journal: Vec<String>,
    pub(super) queries: Vec<QueryCall>,
    pub(super) deletions: Vec<DeleteCall>,
    pub(super) hooks: Vec<HookCall>,
}

pub(super) type Shared = Arc<Mutex<Record>>;

#[derive(Debug, Clone)]
pub(super) struct QueryCall {
    pub(super) team_id: String,
    pub(super) before: DateTime<Utc>,
    pub(super) take: i64,
}

#[derive(Debug, Clone)]
pub(super) struct DeleteCall {
    pub(super) tokens: Vec<String>,
    pub(super) caller: DeleteCaller,
    pub(super) changed_by: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct HookCall {
    pub(super) request: KeyRequest,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) response: JsonData,
    pub(super) caller: DeleteCaller,
    pub(super) changed_by: Option<String>,
}

pub(super) fn token_rows(
    rows: &[RowInput],
) -> Result<Vec<LiteLLMVerificationToken>, serde_json::Error> {
    rows.iter()
        .map(|row| serde_json::from_value(json!({ "token": row.token.as_deref() })))
        .collect()
}

pub(super) struct FakeRows {
    pub(super) record: Shared,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
}

#[async_trait]
impl ExpiredSessionKeyRows for FakeRows {
    async fn find_expired(
        &self,
        team_id: &str,
        before: DateTime<Utc>,
        take: i64,
    ) -> Result<Vec<LiteLLMVerificationToken>, ExpiredRowsError> {
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        record.journal.push("query".to_owned());
        record.queries.push(QueryCall {
            team_id: team_id.to_owned(),
            before,
            take,
        });
        drop(record);
        Ok(self.rows.clone())
    }
}

pub(super) struct FakeLock {
    pub(super) record: Shared,
    pub(super) mode: LockMode,
}

#[async_trait]
impl SessionCleanupLock for FakeLock {
    fn has_cache(&self) -> bool {
        !matches!(self.mode, LockMode::NoCache)
    }

    async fn acquire(&self, cronjob_id: &str) -> Result<Option<bool>, CleanupLockError> {
        self.record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .journal
            .push(format!("acquire:{cronjob_id}"));
        match self.mode {
            LockMode::DeniedFalse => Ok(Some(false)),
            LockMode::DeniedNull => Ok(None),
            LockMode::Absent | LockMode::NoCache | LockMode::Acquired | LockMode::ReleaseFails => {
                Ok(Some(true))
            }
        }
    }

    async fn release(&self, cronjob_id: &str) -> Result<(), CleanupLockError> {
        self.record
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .journal
            .push(format!("release:{cronjob_id}"));
        if matches!(self.mode, LockMode::ReleaseFails) {
            return Err(CleanupLockError {
                message: "release failed".to_owned(),
            });
        }
        Ok(())
    }
}

pub(super) struct FakeDeleter {
    pub(super) record: Shared,
    pub(super) response: JsonData,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) failure: DeleteFailure,
}

#[async_trait]
impl VerificationTokenDeleter for FakeDeleter {
    async fn delete(
        &self,
        tokens: &[String],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<SessionDeletion, SessionDeletionError> {
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        record.journal.push("delete".to_owned());
        record.deletions.push(DeleteCall {
            tokens: tokens.to_vec(),
            caller: caller.clone(),
            changed_by: litellm_changed_by.map(str::to_owned),
        });
        drop(record);
        match self.failure {
            DeleteFailure::Raced => Err(SessionDeletionError::Delete(KeyDeleteError::NoKeysFound)),
            DeleteFailure::Failed => {
                Err(SessionDeletionError::Delete(KeyDeleteError::InvalidRequest))
            }
            DeleteFailure::Clean => Ok(SessionDeletion {
                response: self.response.clone(),
                rows: self.rows.clone(),
            }),
        }
    }
}

pub(super) struct FakeHook {
    pub(super) record: Shared,
    pub(super) failure: HookFailure,
}

#[async_trait]
impl DeletedKeyHook for FakeHook {
    async fn deleted(&self, call: DeletedKeyHookCall<'_>) -> Result<(), HookError> {
        let mut record = self.record.lock().unwrap_or_else(PoisonError::into_inner);
        record.journal.push("hook".to_owned());
        record.hooks.push(HookCall {
            request: call.request.clone(),
            rows: call.rows.to_vec(),
            response: call.response.clone(),
            caller: call.caller.clone(),
            changed_by: call.litellm_changed_by.map(str::to_owned),
        });
        drop(record);
        if matches!(self.failure, HookFailure::Failed) {
            return Err(HookError {
                message: "hook failed".to_owned(),
            });
        }
        Ok(())
    }
}

pub(super) struct FixedClock {
    pub(super) now: DateTime<Utc>,
}

impl CleanupClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }
}
