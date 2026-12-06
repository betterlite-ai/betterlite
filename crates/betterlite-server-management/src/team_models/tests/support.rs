use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_base::team_access::org_roles::OrgRoles;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::team_fields::rows::TeamObjectCache;
use crate::team_models::store::{TeamModelStore, TeamModelStoreError};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Relations {
    pub(super) litellm_model_table: bool,
    pub(super) object_permission: bool,
}

#[derive(Debug, Clone)]
pub(super) struct FakeRow {
    pub(super) models: Option<Vec<String>>,
    pub(super) team_admin: Option<String>,
    pub(super) organization_id: Option<String>,
    pub(super) relations: Relations,
}

impl FakeRow {
    pub(super) fn unrestricted() -> Self {
        Self {
            models: None,
            team_admin: None,
            organization_id: None,
            relations: Relations::default(),
        }
    }
}

pub(super) struct FakeStore {
    team_id: String,
    row: Mutex<Option<FakeRow>>,
    touches: AtomicU32,
}

impl FakeStore {
    pub(super) fn absent(team_id: &str) -> Self {
        Self {
            team_id: team_id.to_owned(),
            row: Mutex::new(None),
            touches: AtomicU32::new(0),
        }
    }

    pub(super) fn with_models(team_id: &str, models: Option<Vec<String>>) -> Self {
        let row = FakeRow {
            models,
            ..FakeRow::unrestricted()
        };
        Self::with_row(team_id, row)
    }

    pub(super) fn with_row(team_id: &str, row: FakeRow) -> Self {
        Self {
            team_id: team_id.to_owned(),
            row: Mutex::new(Some(row)),
            touches: AtomicU32::new(0),
        }
    }

    pub(super) fn stored_models(&self) -> Option<Vec<String>> {
        self.row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|row| row.models.clone())
    }

    pub(super) fn touch_count(&self) -> u32 {
        self.touches.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TeamModelStore for FakeStore {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        if team_id != self.team_id {
            return Ok(None);
        }
        let guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard.as_ref().map(|row| record(&self.team_id, row)))
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        if team_id != self.team_id {
            return Ok(());
        }
        let mut guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(row) = guard.as_mut() {
            let base = match &row.models {
                Some(existing) if !existing.is_empty() => existing.clone(),
                _ => vec![String::from("all-proxy-models")],
            };
            row.models = Some(union(base, models));
        }
        Ok(())
    }

    async fn write_updated_at(
        &self,
        team_id: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        if team_id != self.team_id {
            return Ok(None);
        }
        let guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        let found = guard.as_ref().map(|row| {
            self.touches.fetch_add(1, Ordering::SeqCst);
            record(&self.team_id, row)
        });
        Ok(found)
    }

    async fn write_models(
        &self,
        team_id: &str,
        models: &[String],
        _now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        if team_id != self.team_id {
            return Ok(None);
        }
        let mut guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(row) = guard.as_mut() else {
            return Ok(None);
        };
        row.models = Some(models.to_vec());
        Ok(Some(record(&self.team_id, row)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CachedTeam {
    pub(super) team_id: String,
    pub(super) models: Vec<String>,
    pub(super) litellm_model_table: bool,
    pub(super) object_permission: bool,
}

pub(super) struct FakeCache {
    fail: bool,
    seen: Mutex<Option<CachedTeam>>,
}

impl FakeCache {
    pub(super) fn working() -> Self {
        Self {
            fail: false,
            seen: Mutex::new(None),
        }
    }

    pub(super) fn failing() -> Self {
        Self {
            fail: true,
            seen: Mutex::new(None),
        }
    }

    pub(super) fn seen(&self) -> Option<CachedTeam> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        team_id: &str,
        team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        if self.fail {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        let cached = CachedTeam {
            team_id: team_id.to_owned(),
            models: team.team.fields.base.models.clone(),
            litellm_model_table: team.team.fields.litellm_model_table.is_some(),
            object_permission: team.team.fields.object_permission.is_some(),
        };
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(cached);
        Ok(())
    }
}

pub(super) struct FakeOrgRoles {
    admin_user: Option<String>,
    organization: Option<String>,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.admin_user.as_deref() == Some(user_id)
            && self.organization.as_deref() == Some(organization_id))
    }
}

pub(super) fn access(org_admin: Option<(&str, &str)>) -> TeamAccess {
    let (admin_user, organization) = match org_admin {
        Some((user, org)) => (Some(user.to_owned()), Some(org.to_owned())),
        None => (None, None),
    };
    TeamAccess {
        org_roles: Arc::new(FakeOrgRoles {
            admin_user,
            organization,
        }),
    }
}

pub(super) fn caller(user_id: &str, user_role: Option<UserRole>) -> TeamCaller {
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role,
        team_id: None,
        team_service_account: false,
    }
}

pub(super) fn proxy_admin() -> TeamCaller {
    caller("admin-user", Some(UserRole::ProxyAdmin))
}

pub(super) fn plain_user() -> TeamCaller {
    caller("plain-user", None)
}

fn record(team_id: &str, row: &FakeRow) -> TeamRecord {
    let mut fields = IndexMap::new();
    fields.insert(
        String::from("team_id"),
        JsonData::String(team_id.to_owned()),
    );
    fields.insert(
        String::from("models"),
        string_array(row.models.as_deref().unwrap_or(&[])),
    );
    if let Some(admin) = &row.team_admin {
        fields.insert(String::from("members_with_roles"), members(admin));
    }
    if let Some(organization) = &row.organization_id {
        fields.insert(
            String::from("organization_id"),
            JsonData::String(organization.clone()),
        );
    }
    if row.relations.litellm_model_table {
        fields.insert(String::from("litellm_model_table"), model_table());
    }
    if row.relations.object_permission {
        fields.insert(String::from("object_permission"), object_permission());
    }
    TeamRecord { fields }
}

fn string_array(models: &[String]) -> JsonData {
    JsonData::Array(
        models
            .iter()
            .map(|model| JsonData::String(model.clone()))
            .collect(),
    )
}

fn members(admin: &str) -> JsonData {
    let mut fields = BTreeMap::new();
    fields.insert(String::from("user_id"), JsonData::String(admin.to_owned()));
    fields.insert(
        String::from("role"),
        JsonData::String(String::from("admin")),
    );
    JsonData::Array(vec![JsonData::Object(fields)])
}

fn model_table() -> JsonData {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("id"),
        JsonData::Number(serde_json::Number::from(7_i64)),
    );
    fields.insert(
        String::from("created_by"),
        JsonData::String(String::from("creator")),
    );
    fields.insert(
        String::from("updated_by"),
        JsonData::String(String::from("editor")),
    );
    JsonData::Object(fields)
}

fn object_permission() -> JsonData {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("object_permission_id"),
        JsonData::String(String::from("op-1")),
    );
    JsonData::Object(fields)
}

fn union(base: Vec<String>, extra: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut merged = Vec::new();
    for model in base.into_iter().chain(extra.iter().cloned()) {
        if seen.insert(model.clone()) {
            merged.push(model);
        }
    }
    merged
}
