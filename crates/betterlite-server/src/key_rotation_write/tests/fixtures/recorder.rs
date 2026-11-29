use std::collections::BTreeMap;
use std::error::Error;
use std::io::Error as IoError;
use std::sync::{Mutex, PoisonError};

use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::RotatedEvent;
use crate::key_patch_fields::Row;
use crate::key_rotation_write::error::RotationError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupUpdate {
    Missing,
    Absent,
    Cleared,
    Groups,
}

impl GroupUpdate {
    fn of(update: Option<KeyAccessGroupUpdate<'_>>) -> Self {
        match update {
            None => Self::Missing,
            Some(KeyAccessGroupUpdate::Absent) => Self::Absent,
            Some(KeyAccessGroupUpdate::Cleared) => Self::Cleared,
            Some(KeyAccessGroupUpdate::Groups(_)) => Self::Groups,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndUserBudgetCall {
    pub requested: Option<String>,
    pub existing: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyCall {
    pub regenerate: bool,
    pub empty_body: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeprecatedCall {
    pub old_hash: String,
    pub new_hash: String,
    pub revoke_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCall {
    pub previous: String,
    pub new: String,
    pub update: GroupUpdate,
    pub existing: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueCall {
    pub changed_by: Option<String>,
    pub has_data: bool,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Organization(String),
    Estimates,
    Batch(bool),
    EndUserBudget(EndUserBudgetCall),
    Hook(Row),
    Prepare { request: Row, patch: Row },
    Alias(Option<String>),
    Policy(PolicyCall),
    Permission,
    Jwt(String),
    Archive(String),
    Deprecated(DeprecatedCall),
    UpdateToken(BTreeMap<String, JsonData>),
    Invalidate([Option<String>; 2]),
    DeleteKeyCache(String),
    Evict(Vec<String>),
    Sync(SyncCall),
    Queue(QueueCall),
}

impl Call {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Organization(_) => "organization",
            Self::Estimates => "output_token_estimates",
            Self::Batch(_) => "batch_limits",
            Self::EndUserBudget(_) => "end_user_budget",
            Self::Hook(_) => "update_hook",
            Self::Prepare { .. } => "prepare",
            Self::Alias(_) => "validate_alias",
            Self::Policy(_) => "unified_policy",
            Self::Permission => "object_permission",
            Self::Jwt(_) => "jwt_mapping_keys",
            Self::Archive(_) => "archive",
            Self::Deprecated(_) => "deprecated",
            Self::UpdateToken(_) => "update_token",
            Self::Invalidate(_) => "invalidate_permissions",
            Self::DeleteKeyCache(_) => "delete_key_cache",
            Self::Evict(_) => "evict_mappings",
            Self::Sync(_) => "sync_groups",
            Self::Queue(_) => "queue_rotated",
        }
    }

    #[must_use]
    pub fn organization(self) -> Option<String> {
        let Self::Organization(organization_id) = self else {
            return None;
        };
        Some(organization_id)
    }

    #[must_use]
    pub fn end_user_budget(self) -> Option<EndUserBudgetCall> {
        let Self::EndUserBudget(call) = self else {
            return None;
        };
        Some(call)
    }

    #[must_use]
    pub fn prepare(self) -> Option<BTreeMap<String, JsonData>> {
        let Self::Prepare { request, .. } = self else {
            return None;
        };
        Some(request)
    }

    #[must_use]
    pub fn alias(self) -> Option<Option<String>> {
        let Self::Alias(alias) = self else {
            return None;
        };
        Some(alias)
    }

    #[must_use]
    pub fn policy(self) -> Option<PolicyCall> {
        let Self::Policy(call) = self else {
            return None;
        };
        Some(call)
    }

    #[must_use]
    pub fn deprecated(self) -> Option<DeprecatedCall> {
        let Self::Deprecated(call) = self else {
            return None;
        };
        Some(call)
    }

    #[must_use]
    pub fn update(self) -> Option<BTreeMap<String, JsonData>> {
        let Self::UpdateToken(data) = self else {
            return None;
        };
        Some(data)
    }

    #[must_use]
    pub fn invalidate(self) -> Option<[Option<String>; 2]> {
        let Self::Invalidate(ids) = self else {
            return None;
        };
        Some(ids)
    }

    #[must_use]
    pub fn sync(self) -> Option<SyncCall> {
        let Self::Sync(call) = self else {
            return None;
        };
        Some(call)
    }

    #[must_use]
    pub fn queue(self) -> Option<QueueCall> {
        let Self::Queue(call) = self else {
            return None;
        };
        Some(call)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenUpdate {
    // the row the update wrote: the token hash and key_name the service sent
    Echo,
    Missing,
    Fixed(BTreeMap<String, JsonData>),
}

pub struct Recorder {
    calls: Mutex<Vec<Call>>,
    rotated: Mutex<Option<RotatedEvent>>,
    pub fail_at: Option<&'static str>,
    pub patch: Row,
    pub permission: Option<String>,
    pub update: TokenUpdate,
    pub jwt_keys: Vec<String>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            rotated: Mutex::new(None),
            fail_at: None,
            patch: Row::new(),
            permission: Some(String::from("perm-new")),
            update: TokenUpdate::Echo,
            jwt_keys: vec![String::from("jwt-key")],
        }
    }
}

#[must_use]
pub fn injected(effect: &'static str) -> RotationError {
    let source: Box<dyn Error + Send + Sync> =
        Box::new(IoError::other(format!("injected {effect} failure")));
    RotationError::Effect { effect, source }
}

impl Recorder {
    pub fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    pub fn store_rotated(&self, event: RotatedEvent) {
        *self.rotated.lock().unwrap_or_else(PoisonError::into_inner) = Some(event);
    }

    #[must_use]
    pub fn rotated_event(&self) -> RotatedEvent {
        self.rotated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("the rotated event was queued")
    }

    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.calls().iter().map(Call::name).collect()
    }

    fn failure(&self, name: &'static str) -> Result<(), RotationError> {
        if self.fail_at == Some(name) {
            return Err(injected(name));
        }
        Ok(())
    }

    fn echo(data: &BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
        let mut row = BTreeMap::new();
        if let Some(token) = data.get("token") {
            row.insert(String::from("token"), token.clone());
        }
        if let Some(name) = data.get("key_name") {
            row.insert(String::from("key_name"), name.clone());
        }
        row
    }
}

pub mod rotation_effects;
