use std::cmp::Reverse;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use betterlite_db::postgres_store::errors::DbError;
use chrono::Duration;

use super::super::error::JwtMappingStoreError;
use super::super::store::JwtMappingStore;
use super::super::types::{CreateJwtMapping, JwtMappingChange, JwtMappingRow};
use super::rows::fixed_time;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Create,
    FindUnique,
    Update,
    Delete,
    FindMany,
    Count,
}

impl Operation {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::FindUnique => "find_unique",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::FindMany => "find_many",
            Self::Count => "count",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Database,
    Unique,
    ForeignKey,
}

struct StoreState {
    rows: Vec<JwtMappingRow>,
    failing: Option<(Operation, FailureKind)>,
    events: Vec<String>,
    clock: u32,
    update_result_missing: bool,
}

impl Default for StoreState {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            failing: None,
            events: Vec::new(),
            clock: 1,
            update_result_missing: false,
        }
    }
}

#[derive(Clone)]
pub struct ScriptedStore {
    state: Arc<Mutex<StoreState>>,
}

impl ScriptedStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(StoreState::default())),
        }
    }

    #[must_use]
    pub fn with_rows(rows: Vec<JwtMappingRow>) -> Self {
        let store = Self::new();
        let mut state = lock(&store.state);
        state.rows = rows;
        drop(state);
        store
    }

    #[must_use]
    pub fn failing(operation: Operation) -> Self {
        Self::failing_with(operation, FailureKind::Database)
    }

    #[must_use]
    pub fn failing_with(operation: Operation, kind: FailureKind) -> Self {
        let store = Self::new();
        let mut state = lock(&store.state);
        state.failing = Some((operation, kind));
        drop(state);
        store
    }

    #[must_use]
    pub fn rows(&self) -> Vec<JwtMappingRow> {
        lock(&self.state).rows.clone()
    }

    #[must_use]
    pub fn events(&self) -> Vec<String> {
        lock(&self.state).events.clone()
    }

    pub fn set_update_result_missing(&self, missing: bool) {
        lock(&self.state).update_result_missing = missing;
    }

    pub fn set_failing_with(&self, operation: Operation, kind: FailureKind) {
        lock(&self.state).failing = Some((operation, kind));
    }

    fn failing_error(kind: FailureKind) -> JwtMappingStoreError {
        let error = || Box::new(DbError::NoDbConnected);
        match kind {
            FailureKind::Database => JwtMappingStoreError::Database(error()),
            FailureKind::Unique => JwtMappingStoreError::Unique(error()),
            FailureKind::ForeignKey => JwtMappingStoreError::ForeignKey(error()),
        }
    }
}

fn fail(state: &mut StoreState, operation: Operation) -> Option<FailureKind> {
    state.events.push(operation.name().to_owned());
    match state.failing {
        Some((failing, kind)) if failing == operation => Some(kind),
        Some(_) | None => None,
    }
}

impl Default for ScriptedStore {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait::async_trait]
impl JwtMappingStore for ScriptedStore {
    async fn create(&self, new: CreateJwtMapping) -> Result<JwtMappingRow, JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::Create) {
            return Err(Self::failing_error(kind));
        }
        let clock = state.clock;
        state.clock = state.clock.saturating_add(1);
        let row = JwtMappingRow {
            id: new.id,
            jwt_issuer: new.jwt_issuer,
            jwt_claim_name: new.jwt_claim_name,
            jwt_claim_value: new.jwt_claim_value,
            token: new.token,
            description: new.description,
            is_active: true,
            created_at: fixed_time(clock),
            updated_at: fixed_time(clock),
            created_by: new.created_by,
            updated_by: new.updated_by,
        };
        state.rows.push(row.clone());
        drop(state);
        Ok(row)
    }

    async fn find_unique(&self, id: &str) -> Result<Option<JwtMappingRow>, JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::FindUnique) {
            return Err(Self::failing_error(kind));
        }
        Ok(state.rows.iter().find(|row| row.id == id).cloned())
    }

    async fn update(
        &self,
        id: &str,
        change: JwtMappingChange,
    ) -> Result<Option<JwtMappingRow>, JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::Update) {
            return Err(Self::failing_error(kind));
        }
        let update_result_missing = state.update_result_missing;
        let Some(row) = state.rows.iter_mut().find(|row| row.id == id) else {
            return Ok(None);
        };
        if update_result_missing {
            return Ok(None);
        }
        if change.is_active == Some(None) {
            return Err(Self::failing_error(FailureKind::Database));
        }
        if let Some(issuer) = change.jwt_issuer {
            row.jwt_issuer = issuer;
        }
        if let Some(description) = change.description {
            row.description = description;
        }
        if let Some(is_active) = change.is_active {
            row.is_active = is_active.unwrap_or(true);
        }
        if let Some(token) = change.token {
            row.token = token;
        }
        row.updated_by = change.updated_by;
        row.updated_at = row
            .updated_at
            .checked_add_signed(Duration::hours(1))
            .unwrap_or(row.updated_at);
        let updated = row.clone();
        drop(state);
        Ok(Some(updated))
    }

    async fn delete(&self, id: &str) -> Result<(), JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::Delete) {
            return Err(Self::failing_error(kind));
        }
        state.rows.retain(|row| row.id != id);
        drop(state);
        Ok(())
    }

    async fn find_many(
        &self,
        skip: i64,
        take: i64,
    ) -> Result<Vec<JwtMappingRow>, JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::FindMany) {
            return Err(Self::failing_error(kind));
        }
        let mut rows = state.rows.clone();
        drop(state);
        rows.sort_by_key(|row| Reverse(row.created_at));
        let start = usize::try_from(skip).unwrap_or(usize::MAX);
        let limit = usize::try_from(take).unwrap_or(0);
        Ok(rows.into_iter().skip(start).take(limit).collect())
    }

    async fn count(&self) -> Result<i64, JwtMappingStoreError> {
        let mut state = lock(&self.state);
        if let Some(kind) = fail(&mut state, Operation::Count) {
            return Err(Self::failing_error(kind));
        }
        Ok(i64::try_from(state.rows.len()).unwrap_or(i64::MAX))
    }
}
