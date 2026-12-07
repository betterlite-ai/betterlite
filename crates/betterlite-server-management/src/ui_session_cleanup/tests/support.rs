use std::io;
use std::str::from_utf8;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::errors::DbError;
use chrono::{DateTime, Utc};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use crate::key_delete::caller::DeleteCaller;
use crate::key_delete::error::KeyDeleteError;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::ui_session_cleanup::error::{
    CleanupError, CleanupLockError, ExpiredRowsError, HookError, SessionDeletionError,
};
use crate::ui_session_cleanup::manager::ExpiredUiSessionCleanupManager;
use crate::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, DeletedKeyHookCall, ExpiredSessionKeyRows, SessionCleanupLock,
    SessionDeletion, VerificationTokenDeleter,
};

pub(super) const NOW: &str = "2026-01-01T00:00:00+00:00";
pub(super) const JOB: &str = "litellm_expired_ui_session_key_cleanup_job";
pub(super) const INTERNAL: &str = "litellm_internal_jobs";

pub(super) fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .unwrap()
        .with_timezone(&Utc)
}

pub(super) fn row(token: Option<&str>) -> LiteLLMVerificationToken {
    let source = format!(r#"{{"token": {}}}"#, optional_text(token));
    serde_json::from_str(&source).unwrap()
}

pub(super) fn data(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn optional_text(value: Option<&str>) -> String {
    serde_json::to_string(&value).unwrap()
}

#[derive(Default)]
pub(super) struct Record {
    pub(super) journal: Vec<String>,
    pub(super) queries: Vec<QueryCall>,
    pub(super) deletions: Vec<DeleteCall>,
    pub(super) hooks: Vec<HookCall>,
}

pub(super) type Shared = Arc<Mutex<Record>>;

pub(super) fn shared() -> Shared {
    Arc::new(Mutex::new(Record::default()))
}

pub(super) fn guard(record: &Shared) -> MutexGuard<'_, Record> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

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

pub(super) struct FakeRows {
    pub(super) record: Shared,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) fail: bool,
}

#[async_trait]
impl ExpiredSessionKeyRows for FakeRows {
    async fn find_expired(
        &self,
        team_id: &str,
        before: DateTime<Utc>,
        take: i64,
    ) -> Result<Vec<LiteLLMVerificationToken>, ExpiredRowsError> {
        let mut record = guard(&self.record);
        record.journal.push("query".to_owned());
        record.queries.push(QueryCall {
            team_id: team_id.to_owned(),
            before,
            take,
        });
        drop(record);
        if self.fail {
            return Err(ExpiredRowsError::Database(DbError::NoDbConnected));
        }
        Ok(self.rows.clone())
    }
}

#[derive(Clone, Copy)]
pub(super) enum CacheState {
    Present,
    Absent,
    VanishesAfterFirstLook,
}

pub(super) struct FakeLock {
    pub(super) record: Shared,
    pub(super) cache: CacheState,
    pub(super) acquire: Option<bool>,
    pub(super) release_fails: bool,
    cache_calls: AtomicUsize,
}

#[async_trait]
impl SessionCleanupLock for FakeLock {
    fn has_cache(&self) -> bool {
        match self.cache {
            CacheState::Present => true,
            CacheState::Absent => false,
            CacheState::VanishesAfterFirstLook => {
                self.cache_calls.fetch_add(1, Ordering::Relaxed) == 0
            }
        }
    }

    async fn acquire(&self, cronjob_id: &str) -> Result<Option<bool>, CleanupLockError> {
        guard(&self.record)
            .journal
            .push(format!("acquire:{cronjob_id}"));
        Ok(self.acquire)
    }

    async fn release(&self, cronjob_id: &str) -> Result<(), CleanupLockError> {
        guard(&self.record)
            .journal
            .push(format!("release:{cronjob_id}"));
        if self.release_fails {
            return Err(CleanupLockError {
                message: "release failed".to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) enum LockSetup {
    Absent,
    NoCache,
    DeniedFalse,
    DeniedNull,
    Acquired,
    ReleaseFails,
    CacheVanishes,
}

impl LockSetup {
    pub(super) fn fake(self, record: &Shared) -> Option<Box<dyn SessionCleanupLock>> {
        let (cache, acquire, release_fails) = match self {
            Self::Absent => return None,
            Self::NoCache => (CacheState::Absent, Some(true), false),
            Self::DeniedFalse => (CacheState::Present, Some(false), false),
            Self::DeniedNull => (CacheState::Present, None, false),
            Self::Acquired => (CacheState::Present, Some(true), false),
            Self::ReleaseFails => (CacheState::Present, Some(true), true),
            Self::CacheVanishes => (CacheState::VanishesAfterFirstLook, Some(true), false),
        };
        Some(Box::new(FakeLock {
            record: Arc::clone(record),
            cache,
            acquire,
            release_fails,
            cache_calls: AtomicUsize::new(0),
        }))
    }
}

#[derive(Clone, Copy)]
pub(super) enum DeletionFault {
    Raced,
    Failed,
}

pub(super) struct FakeDeleter {
    pub(super) record: Shared,
    pub(super) response: JsonData,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) fault: Option<DeletionFault>,
}

#[async_trait]
impl VerificationTokenDeleter for FakeDeleter {
    async fn delete(
        &self,
        tokens: &[String],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<SessionDeletion, SessionDeletionError> {
        let mut record = guard(&self.record);
        record.journal.push("delete".to_owned());
        record.deletions.push(DeleteCall {
            tokens: tokens.to_vec(),
            caller: caller.clone(),
            changed_by: litellm_changed_by.map(str::to_owned),
        });
        drop(record);
        match &self.fault {
            Some(DeletionFault::Raced) => {
                Err(SessionDeletionError::Delete(KeyDeleteError::NoKeysFound))
            }
            Some(DeletionFault::Failed) => {
                Err(SessionDeletionError::Delete(KeyDeleteError::InvalidRequest))
            }
            None => Ok(SessionDeletion {
                response: self.response.clone(),
                rows: self.rows.clone(),
            }),
        }
    }
}

pub(super) struct FakeHook {
    pub(super) record: Shared,
    pub(super) fails: bool,
}

#[async_trait]
impl DeletedKeyHook for FakeHook {
    async fn deleted(&self, call: DeletedKeyHookCall<'_>) -> Result<(), HookError> {
        let mut record = guard(&self.record);
        record.journal.push("hook".to_owned());
        record.hooks.push(HookCall {
            request: call.request.clone(),
            rows: call.rows.to_vec(),
            response: call.response.clone(),
            caller: call.caller.clone(),
            changed_by: call.litellm_changed_by.map(str::to_owned),
        });
        drop(record);
        if self.fails {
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

pub(super) struct Harness {
    pub(super) record: Shared,
    pub(super) rows: Vec<LiteLLMVerificationToken>,
    pub(super) rows_fail: bool,
    pub(super) lock: LockSetup,
    pub(super) response: JsonData,
    pub(super) deletion_rows: Vec<LiteLLMVerificationToken>,
    pub(super) deletion_fault: Option<DeletionFault>,
    pub(super) hook_fails: bool,
    pub(super) batch_size: i64,
}

impl Harness {
    pub(super) fn new() -> Self {
        Self {
            record: shared(),
            rows: vec![row(Some("session-token"))],
            rows_fail: false,
            lock: LockSetup::Absent,
            response: JsonData::Null,
            deletion_rows: Vec::new(),
            deletion_fault: None,
            hook_fails: false,
            batch_size: 1000,
        }
    }

    pub(super) async fn cleanup(&self) -> Result<i64, CleanupError> {
        let rows = FakeRows {
            record: Arc::clone(&self.record),
            rows: self.rows.clone(),
            fail: self.rows_fail,
        };
        let lock = self.lock.fake(&self.record);
        let deleter = FakeDeleter {
            record: Arc::clone(&self.record),
            response: self.response.clone(),
            rows: self.deletion_rows.clone(),
            fault: self.deletion_fault,
        };
        let hook = FakeHook {
            record: Arc::clone(&self.record),
            fails: self.hook_fails,
        };
        let clock = FixedClock { now: now() };
        let manager = ExpiredUiSessionCleanupManager {
            rows: &rows,
            lock: lock.as_deref(),
            deleter: &deleter,
            hook: &hook,
            clock: &clock,
            batch_size: self.batch_size,
        };
        manager.cleanup_expired_keys().await
    }

    pub(super) fn journal(&self) -> Vec<String> {
        guard(&self.record).journal.clone()
    }

    pub(super) fn queries(&self) -> Vec<QueryCall> {
        guard(&self.record).queries.clone()
    }

    pub(super) fn deletions(&self) -> Vec<DeleteCall> {
        guard(&self.record).deletions.clone()
    }

    pub(super) fn hooks(&self) -> Vec<HookCall> {
        guard(&self.record).hooks.clone()
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
