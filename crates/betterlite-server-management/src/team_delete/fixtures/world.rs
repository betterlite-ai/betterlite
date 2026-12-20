use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::{Deserialize, Serialize};

use super::decode::{caller_auth, key_from_json, team_from_json, user_from_json};
use crate::team_delete::error::TeamDeleteError;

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
        let teams = teams_by_id(&spec.teams)?;
        let audit_teams = teams_by_id(&spec.audit_teams)?;
        let keys = spec
            .keys
            .iter()
            .map(key_from_json)
            .collect::<Result<Vec<_>, String>>()?;
        let users = spec
            .users
            .iter()
            .map(user_from_json)
            .collect::<Result<Vec<_>, String>>()?;
        let mut memberships = Vec::with_capacity(spec.memberships.len());
        for row in &spec.memberships {
            memberships.push(membership_of(row)?);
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
    #[must_use]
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

    pub fn record_joined(&mut self, name: &str, values: &[String]) {
        self.events.push(format!("{name}:{}", values.join(",")));
    }

    #[must_use]
    pub fn should_fail(&self, stage: Stage) -> bool {
        self.fail_at == Some(stage)
    }

    pub fn fail_database(&self, stage: Stage) -> Result<(), TeamDeleteError> {
        if self.should_fail(stage) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        Ok(())
    }

    pub fn fail_query(&self, stage: Stage) -> Result<(), TeamQueryError> {
        if self.should_fail(stage) {
            return Err(TeamQueryError::Database {
                source: DbError::NoDbConnected,
            });
        }
        Ok(())
    }

    pub fn drop_keys(&mut self, team_ids: &[String]) {
        self.keys
            .retain(|key| key.team_id.as_ref().is_none_or(|id| !team_ids.contains(id)));
    }

    #[must_use]
    pub fn keys_for(&self, team_ids: &[String]) -> Vec<LiteLLMVerificationToken> {
        self.keys
            .iter()
            .filter(|key| key.team_id.as_ref().is_some_and(|id| team_ids.contains(id)))
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn users_by_email(&self, emails: &[String]) -> Vec<LiteLLMUserTable> {
        let wanted: BTreeSet<String> = emails.iter().map(|email| email.to_lowercase()).collect();
        self.users
            .iter()
            .filter(|user| {
                user.user_email
                    .as_ref()
                    .is_some_and(|email| wanted.contains(&email.to_lowercase()))
            })
            .cloned()
            .collect()
    }
}

fn teams_by_id(rows: &[JsonData]) -> Result<BTreeMap<String, LiteLLMTeamTable>, String> {
    let mut teams = BTreeMap::new();
    for row in rows {
        let team = team_from_json(row)?;
        teams.insert(team.fields.base.team_id.clone(), team);
    }
    Ok(teams)
}

fn membership_of(row: &JsonData) -> Result<(String, String), String> {
    let encoded = serde_json::to_string(row).map_err(|error| error.to_string())?;
    let membership: MembershipSpec =
        serde_json::from_str(&encoded).map_err(|error| error.to_string())?;
    Ok((membership.user_id, membership.team_id))
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}
