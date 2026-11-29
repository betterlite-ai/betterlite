use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Mutex, PoisonError};

use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};

use crate::access_group_sync::key::KeyAccessGroupUpdate;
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

#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Organization(String),
    Estimates,
    Batch,
    EndUserBudget {
        requested: Option<String>,
        existing: Option<String>,
    },
    Hook(Row),
    Prepare {
        request: Row,
        patch: Row,
    },
    Alias(Option<String>),
    Policy {
        regenerate: bool,
        empty_body: bool,
    },
    Permission,
    Jwt(String),
    Archive(String),
    Deprecated {
        old_hash: String,
        new_hash: String,
        revoke_at: DateTime<Utc>,
    },
    UpdateToken(BTreeMap<String, JsonData>),
    Invalidate([Option<String>; 2]),
    DeleteKeyCache(String),
    Evict(Vec<String>),
    Sync {
        previous: String,
        new: String,
        update: GroupUpdate,
        existing: Option<Vec<String>>,
    },
    Queue {
        changed_by: Option<String>,
        has_data: bool,
        key: String,
    },
}

impl Call {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Organization(_) => "organization",
            Self::Estimates => "output_token_estimates",
            Self::Batch => "batch_limits",
            Self::EndUserBudget { .. } => "end_user_budget",
            Self::Hook(_) => "update_hook",
            Self::Prepare { .. } => "prepare",
            Self::Alias(_) => "validate_alias",
            Self::Policy { .. } => "unified_policy",
            Self::Permission => "object_permission",
            Self::Jwt(_) => "jwt_mapping_keys",
            Self::Archive(_) => "archive",
            Self::Deprecated { .. } => "deprecated",
            Self::UpdateToken(_) => "update_token",
            Self::Invalidate(_) => "invalidate_permissions",
            Self::DeleteKeyCache(_) => "delete_key_cache",
            Self::Evict(_) => "evict_mappings",
            Self::Sync { .. } => "sync_groups",
            Self::Queue { .. } => "queue_rotated",
        }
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
            fail_at: None,
            patch: Row::new(),
            permission: Some(String::from("perm-new")),
            update: TokenUpdate::Echo,
            jwt_keys: vec![String::from("jwt-key")],
        }
    }
}

pub fn injected(effect: &'static str) -> RotationError {
    let source: Box<dyn Error + Send + Sync> =
        Box::new(std::io::Error::other(format!("injected {effect} failure")));
    RotationError::effect(effect, source)
}

impl Recorder {
    pub fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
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
