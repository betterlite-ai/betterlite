use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::projection::user_record_to_model;
use serde::{Deserialize, Serialize};

// the stage a scenario makes fail; Read and AuditRead are the two reads the route answers differently
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Read,
    Archive,
    AuditRead,
    TeamKeys,
    KeyArchive,
    KeyDelete,
    KeyAudit,
    Models,
    UserSweep,
    MembershipDelete,
    EmailLookup,
    FinalTx,
    MemberSpend,
    Sync,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerSpec {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub user_role: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub metadata: Option<JsonData>,
    #[serde(default)]
    pub team_metadata: Option<JsonData>,
    #[serde(default)]
    pub org_admin: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    #[serde(default)]
    pub team_ids: Vec<String>,
    #[serde(default)]
    pub teams: Vec<JsonData>,
    #[serde(default)]
    pub audit_teams: Vec<JsonData>,
    #[serde(default)]
    pub keys: Vec<JsonData>,
    #[serde(default)]
    pub jwt_cache_keys: Vec<String>,
    #[serde(default)]
    pub users: Vec<JsonData>,
    #[serde(default)]
    pub memberships: Vec<JsonData>,
    #[serde(default)]
    pub audit_enabled: bool,
    #[serde(default)]
    pub fail_at: Option<Stage>,
    #[serde(default)]
    pub caller: CallerSpec,
    #[serde(default)]
    pub litellm_changed_by: Option<String>,
}

// the memberships a fixture seeds, as (user_id, team_id) in input order
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipSpec {
    pub user_id: String,
    pub team_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditRecord {
    pub object_id: String,
    pub changed_by: Option<String>,
    pub changed_by_api_key: Option<String>,
    pub before_value: String,
    pub updated_values: String,
}

pub struct World {
    pub teams: BTreeMap<String, LiteLLMTeamTable>,
    pub audit_teams: BTreeMap<String, LiteLLMTeamTable>,
    pub keys: Vec<LiteLLMVerificationToken>,
    pub jwt_cache_keys: Vec<String>,
    pub users: Vec<LiteLLMUserTable>,
    pub memberships: Vec<(String, String)>,
    pub archives: Vec<JsonValue>,
    pub archived_keys: Vec<String>,
    pub events: Vec<String>,
    pub audits: Vec<AuditRecord>,
    pub key_audits: Vec<String>,
    pub deleted: BTreeSet<String>,
    pub fail_at: Option<Stage>,
    pub audit_enabled: bool,
    pub auth: UserAPIKeyAuth,
    pub litellm_changed_by: Option<String>,
}

impl World {
    pub fn from_spec(spec: &Spec) -> Result<Self, String> {
        let mut teams = BTreeMap::new();
        for row in &spec.teams {
            let team = team_from_json(row)?;
            teams.insert(team.fields.base.team_id.clone(), team);
        }
        let mut audit_teams = BTreeMap::new();
        for row in &spec.audit_teams {
            let team = team_from_json(row)?;
            audit_teams.insert(team.fields.base.team_id.clone(), team);
        }
        let mut keys = Vec::with_capacity(spec.keys.len());
        for row in &spec.keys {
            keys.push(key_from_json(row)?);
        }
        let mut users = Vec::with_capacity(spec.users.len());
        for row in &spec.users {
            users.push(user_from_json(row)?);
        }
        let mut memberships = Vec::with_capacity(spec.memberships.len());
        for row in &spec.memberships {
            let membership: MembershipSpec = serde_json::from_str(
                &serde_json::to_string(row).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            memberships.push((membership.user_id, membership.team_id));
        }
        Ok(Self {
            teams,
            audit_teams,
            keys,
            jwt_cache_keys: spec.jwt_cache_keys.clone(),
            users,
            memberships,
            archives: Vec::new(),
            archived_keys: Vec::new(),
            events: Vec::new(),
            audits: Vec::new(),
            key_audits: Vec::new(),
            deleted: BTreeSet::new(),
            fail_at: spec.fail_at,
            audit_enabled: spec.audit_enabled,
            auth: caller_auth(&spec.caller)?,
            litellm_changed_by: spec.litellm_changed_by.clone(),
        })
    }

    // the audit re-read falls back to the live rows unless the fixture seeds its own view
    pub fn audit_view(&self, team_id: &str) -> Option<LiteLLMTeamTable> {
        if self.audit_teams.is_empty() {
            return self.teams.get(team_id).cloned();
        }
        self.audit_teams.get(team_id).cloned()
    }

    pub fn remove_team_from_users(&mut self, team_id: &str) {
        for user in &mut self.users {
            user.teams.retain(|team| team != team_id);
        }
    }

    pub fn remove_memberships(&mut self, team_ids: &[String]) {
        self.memberships
            .retain(|(_, team_id)| !team_ids.contains(team_id));
    }

    pub fn remove_teams(&mut self, team_ids: &[String]) {
        for team_id in team_ids {
            self.teams.remove(team_id);
            self.deleted.insert(team_id.clone());
        }
    }
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

pub fn team_from_json(value: &JsonData) -> Result<LiteLLMTeamTable, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    let record = TeamRecord::parse(text.as_bytes()).map_err(|error| error.to_string())?;
    let team = decode_team_record(record.as_ref()).map_err(|error| error.to_string())?;
    team.ok_or_else(|| String::from("a team row is required"))
}

pub fn key_from_json(value: &JsonData) -> Result<LiteLLMVerificationToken, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    decode_token_record(text.as_bytes()).map_err(|error| error.to_string())
}

pub fn user_from_json(value: &JsonData) -> Result<LiteLLMUserTable, String> {
    let user = user_record_to_model(Some(value)).map_err(|error| error.to_string())?;
    user.ok_or_else(|| String::from("a user row is required"))
}

pub fn caller_auth(spec: &CallerSpec) -> Result<UserAPIKeyAuth, String> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    insert(&mut fields, "user_id", spec.user_id.as_ref());
    insert(&mut fields, "user_role", spec.user_role.as_ref());
    insert(&mut fields, "api_key", spec.api_key.as_ref());
    insert(&mut fields, "team_id", spec.team_id.as_ref());
    if let Some(metadata) = &spec.metadata {
        fields.insert(String::from("metadata"), metadata.clone());
    }
    if let Some(metadata) = &spec.team_metadata {
        fields.insert(String::from("team_metadata"), metadata.clone());
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(|error| error.to_string())
}

fn insert(fields: &mut BTreeMap<String, JsonData>, name: &str, value: Option<&String>) {
    if let Some(value) = value {
        fields.insert(String::from(name), JsonData::String(value.clone()));
    }
}

// the five text-encoded archive fields and the four instants compare structurally on both sides
pub fn normalize_archive(value: &mut JsonValue) {
    normalize_value(value, true);
}

pub fn normalize_value(value: &mut JsonValue, field: bool) {
    match value {
        JsonValue::Object(fields) => {
            for (name, field) in fields {
                if is_instant(name) && !field.is_null() {
                    *field = JsonValue::String(String::from("<timestamp>"));
                    continue;
                }
                let encoded = is_json_encoded(name) && matches!(field, JsonValue::String(_));
                normalize_value(field, encoded);
            }
        }
        JsonValue::Array(entries) => {
            for entry in entries {
                normalize_value(entry, false);
            }
        }
        JsonValue::String(text) if field => {
            let parsed = serde_json::from_str::<JsonValue>(text);
            if let Ok(mut parsed) = parsed {
                normalize_value(&mut parsed, false);
                *value = parsed;
            }
        }
        JsonValue::String(_) => {}
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn is_instant(name: &str) -> bool {
    matches!(
        name,
        "created_at" | "updated_at" | "deleted_at" | "budget_reset_at"
    )
}

fn is_json_encoded(name: &str) -> bool {
    matches!(
        name,
        "members_with_roles"
            | "metadata"
            | "model_spend"
            | "model_max_budget"
            | "router_settings"
            | "before_value"
    )
}
