use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_fields::rows::TeamObjectCache;
use betterlite_server_management::team_models::store::{TeamModelStore, TeamModelStoreError};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::{CallerInput, TeamInput};

// the row semantics LiteLLM's two statements have: the append SQL's sentinel and DISTINCT,
// and the delete's snapshot write
pub(super) struct FakeStore {
    row: Mutex<Option<FakeRow>>,
}

struct FakeRow {
    team_id: String,
    models: Option<Vec<String>>,
    team_admin: Option<String>,
    organization_id: Option<String>,
    litellm_model_table: bool,
    object_permission: bool,
}

impl FakeStore {
    pub(super) fn new(team: Option<&TeamInput>) -> Self {
        let row = team.map(|team| FakeRow {
            team_id: team.team_id.clone(),
            models: team.models.clone(),
            team_admin: team.team_admin.clone(),
            organization_id: team.organization_id.clone(),
            litellm_model_table: team.litellm_model_table,
            object_permission: team.object_permission,
        });
        Self {
            row: Mutex::new(row),
        }
    }
}

#[async_trait]
impl TeamModelStore for FakeStore {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard
            .as_ref()
            .filter(|row| row.team_id == team_id)
            .map(record))
    }

    async fn append_models(
        &self,
        team_id: &str,
        models: &[String],
    ) -> Result<(), TeamModelStoreError> {
        let mut guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(row) = guard.as_mut().filter(|row| row.team_id == team_id) else {
            return Ok(());
        };
        let base = match row.models.take() {
            Some(existing) if !existing.is_empty() => existing,
            Some(_) | None => vec![String::from("all-proxy-models")],
        };
        row.models = Some(union(base, models));
        Ok(())
    }

    async fn write_updated_at(
        &self,
        team_id: &str,
        _now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(guard
            .as_ref()
            .filter(|row| row.team_id == team_id)
            .map(record))
    }

    async fn write_models(
        &self,
        team_id: &str,
        models: &[String],
        _now: DateTime<Utc>,
    ) -> Result<Option<TeamRecord>, TeamModelStoreError> {
        let mut guard = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(row) = guard.as_mut().filter(|row| row.team_id == team_id) else {
            return Ok(None);
        };
        row.models = Some(models.to_vec());
        Ok(Some(record(row)))
    }
}

struct Seen {
    team_id: String,
    models: Vec<String>,
    litellm_model_table: bool,
    object_permission: bool,
}

pub(super) struct FakeCache {
    seen: Mutex<Option<Seen>>,
}

impl FakeCache {
    pub(super) const fn new() -> Self {
        Self {
            seen: Mutex::new(None),
        }
    }

    pub(super) fn summary(&self) -> Value {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|seen| {
                json!({
                    "team_id": seen.team_id,
                    "models": seen.models,
                    "litellm_model_table": seen.litellm_model_table,
                    "object_permission": seen.object_permission,
                })
            })
            .unwrap_or(Value::Null)
    }
}

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        team_id: &str,
        team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        let seen = Seen {
            team_id: team_id.to_owned(),
            models: team.team.fields.base.models.clone(),
            litellm_model_table: team.team.fields.litellm_model_table.is_some(),
            object_permission: team.team.fields.object_permission.is_some(),
        };
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(seen);
        Ok(())
    }
}

// LiteLLM's real lookup answers from its organization table; the helper decides that answer
pub(super) struct HelperOrgRoles {
    admin_user: Option<String>,
}

#[async_trait]
impl OrgRoles for HelperOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(!organization_id.is_empty() && self.admin_user.as_deref() == Some(user_id))
    }
}

pub(super) fn access(caller: &CallerInput) -> TeamAccess {
    let admin_user = caller.user_id.clone().filter(|_| caller.org_admin);
    TeamAccess {
        org_roles: Arc::new(HelperOrgRoles { admin_user }),
    }
}

fn record(row: &FakeRow) -> TeamRecord {
    let mut fields = IndexMap::new();
    fields.insert(
        String::from("team_id"),
        JsonData::String(row.team_id.clone()),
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
    if row.litellm_model_table {
        fields.insert(String::from("litellm_model_table"), model_table());
    }
    if row.object_permission {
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
