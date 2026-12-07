use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_cache::backend::BackendError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate, MetricValue};
use betterlite_server_base::audit_events::identity::{CallerIdentity, get_audit_log_changed_by};
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
use secrecy::ExposeSecret as _;
use serde::ser::Error as _;

use super::world::{AuditRecord, Stage, World, lock};
use crate::access_group_sync::team::TeamSyncError;
use crate::key_archive::KeyArchiveError;
use crate::key_archive::clock::ArchiveClock;
use crate::key_events::types::KeyEventCaller;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::team_delete::audit::{TeamAuditEntry, TeamDeleteAudit};
use crate::team_delete::cache::{JwtCacheKeys, TeamDeleteCache};
use crate::team_delete::error::{TeamDeleteError, TeamKeyAuditError};
use crate::team_delete::ports::{TeamDeleteTables, TeamModelDeletion};

pub struct FakeTables {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamDeleteTables for FakeTables {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        let mut state = lock(&self.state);
        state.events.push(format!("read:{team_id}"));
        if state.fail_at == Some(Stage::Read) {
            return Err(TeamQueryError::Database(DbError::NoDbConnected));
        }
        Ok(state.teams.get(team_id).cloned())
    }

    async fn find_team_for_audit(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        let mut state = lock(&self.state);
        state.events.push(format!("audit_read:{team_id}"));
        if state.fail_at == Some(Stage::AuditRead) {
            return Err(TeamQueryError::Database(DbError::NoDbConnected));
        }
        Ok(state.audit_view(team_id))
    }

    async fn archive_teams(&self, records: &[JsonValue]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        let ids = record_team_ids(records);
        state.events.push(format!("archive:{}", ids.join(",")));
        if state.fail_at == Some(Stage::Archive) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        state.archives.extend(records.iter().cloned());
        Ok(())
    }

    async fn team_keys(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("keys:{}", team_ids.join(",")));
        if state.fail_at == Some(Stage::TeamKeys) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        Ok(state
            .keys
            .iter()
            .filter(|key| {
                key.team_id
                    .as_ref()
                    .is_some_and(|team_id| team_ids.contains(team_id))
            })
            .cloned()
            .collect())
    }

    async fn archive_keys(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
        _litellm_changed_by: Option<&str>,
        _clock: &dyn ArchiveClock,
    ) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        let tokens = key_tokens(keys);
        state
            .events
            .push(format!("key_archive:{}", tokens.join(",")));
        if state.fail_at == Some(Stage::KeyArchive) {
            return Err(TeamDeleteError::KeyArchive(KeyArchiveError::Database {
                source: DbError::NoDbConnected,
            }));
        }
        state.archived_keys.extend(tokens);
        Ok(())
    }

    async fn delete_team_keys(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("key_delete:{}", team_ids.join(",")));
        if state.fail_at == Some(Stage::KeyDelete) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        state.keys.retain(|key| {
            key.team_id
                .as_ref()
                .is_none_or(|team_id| !team_ids.contains(team_id))
        });
        Ok(())
    }

    async fn strip_user_reference(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("user_sweep:{team_id}"));
        if state.fail_at == Some(Stage::UserSweep) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        state.remove_team_from_users(team_id);
        Ok(())
    }

    async fn delete_memberships(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("membership_delete:{}", team_ids.join(",")));
        if state.fail_at == Some(Stage::MembershipDelete) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        state.remove_memberships(team_ids);
        Ok(())
    }

    async fn users_by_emails(
        &self,
        emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, TeamDeleteError> {
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("email_lookup:{}", emails.join(",")));
        if state.fail_at == Some(Stage::EmailLookup) {
            return Err(TeamDeleteError::UserLookup(DbError::NoDbConnected));
        }
        Ok(state
            .users
            .iter()
            .filter(|user| {
                user.user_email.as_ref().is_some_and(|email| {
                    emails
                        .iter()
                        .any(|wanted| wanted.to_lowercase() == email.to_lowercase())
                })
            })
            .cloned()
            .collect())
    }

    async fn delete_teams_and_resweep(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        let mut sorted: Vec<&String> = team_ids.iter().collect();
        sorted.sort_unstable();
        for team_id in sorted {
            state.events.push(format!("final_lock:{team_id}"));
        }
        state
            .events
            .push(format!("final_delete:{}", team_ids.join(",")));
        for team_id in team_ids {
            state.events.push(format!("final_user_sweep:{team_id}"));
        }
        state
            .events
            .push(format!("final_membership_delete:{}", team_ids.join(",")));
        if state.fail_at == Some(Stage::FinalTx) {
            return Err(TeamDeleteError::Database(DbError::NoDbConnected));
        }
        state.remove_teams(team_ids);
        for team_id in team_ids {
            state.remove_team_from_users(team_id);
        }
        state.remove_memberships(team_ids);
        Ok(())
    }

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("sync:{team_id}"));
        if state.fail_at == Some(Stage::Sync) {
            return Err(TeamDeleteError::Sync(TeamSyncError::Database(
                DbError::NoDbConnected,
            )));
        }
        Ok(())
    }
}

pub struct FakeModels {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamModelDeletion for FakeModels {
    async fn delete_team_models(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut state = lock(&self.state);
        state.events.push(format!("models:{}", team_ids.join(",")));
        if state.fail_at == Some(Stage::Models) {
            return Err(TeamDeleteError::Models(
                ModelTeamAssignmentError::NoDatabase,
            ));
        }
        Ok(())
    }
}

pub struct FakeAudit {
    pub state: Arc<Mutex<World>>,
}

impl TeamDeleteAudit for FakeAudit {
    fn is_enabled(&self) -> bool {
        lock(&self.state).audit_enabled
    }

    fn schedule_team_deleted(&self, entry: &TeamAuditEntry<'_>) {
        let caller = entry.caller;
        let changed_by = get_audit_log_changed_by(
            entry.litellm_changed_by,
            caller,
            entry.litellm_proxy_admin_name,
        );
        let changed_by_api_key = caller
            .api_key
            .as_ref()
            .map(|api_key| api_key.expose_secret().to_owned());
        let mut state = lock(&self.state);
        state.audits.push(AuditRecord {
            object_id: entry.object_id.to_owned(),
            changed_by,
            changed_by_api_key,
            before_value: entry.before_value.to_owned(),
            updated_values: String::from("{}"),
        });
    }

    fn schedule_key_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &KeyEventCaller,
        _litellm_changed_by: Option<&str>,
    ) -> Result<(), TeamKeyAuditError> {
        // create_key_deleted_audit_logs returns before it builds a task while audit logging is off
        if !lock(&self.state).audit_enabled {
            return Ok(());
        }
        let mut state = lock(&self.state);
        if state.fail_at == Some(Stage::KeyAudit) {
            return Err(TeamKeyAuditError::Row(serde_json::Error::custom(
                "the key row cannot be encoded",
            )));
        }
        state.key_audits.extend(key_tokens(keys));
        Ok(())
    }
}

pub struct FakeCache {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamDeleteCache for FakeCache {
    async fn delete_key_objects(&self, hashed_tokens: &[String]) {
        if hashed_tokens.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("key_cache:{}", hashed_tokens.join(",")));
    }

    async fn evict_jwt_keys(&self, cache_keys: &[String]) {
        if cache_keys.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("jwt_evict:{}", cache_keys.join(",")));
    }

    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>) {
        let mut state = lock(&self.state);
        state.events.push(format!(
            "team_cache:{team_id}:{}",
            team_alias.unwrap_or_default()
        ));
    }

    async fn evict_member_objects(&self, user_ids: &[String]) {
        if user_ids.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("member_evict:{}", user_ids.join(",")));
    }

    async fn invalidate_member_spend(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("member_spend:{team_id}:{user_id}"));
        if state.fail_at == Some(Stage::MemberSpend) {
            return Err(InvalidationError::Memory(Box::new(
                BackendError::Unsupported("test"),
            )));
        }
        Ok(())
    }
}

pub struct FakeJwt {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl JwtCacheKeys for FakeJwt {
    async fn cache_keys(&self, hashed_tokens: &[String]) -> Result<Vec<String>, TeamDeleteError> {
        let state = lock(&self.state);
        if hashed_tokens.is_empty() {
            return Ok(Vec::new());
        }
        Ok(state.jwt_cache_keys.clone())
    }
}

pub struct FakeOrgRoles {
    pub org_admin: bool,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.org_admin)
    }
}

#[derive(Clone, Default)]
pub struct JournalGauge {
    pub journal: Arc<Mutex<Vec<String>>>,
    pub labels: Vec<(String, String)>,
}

impl Collector for JournalGauge {
    fn labels(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            journal: Arc::clone(&self.journal),
            labels: labels
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn update(&self, update: MetricUpdate) {
        let MetricUpdate::Set(MetricValue::Finite(value)) = update else {
            return;
        };
        let mut journal = lock(&self.journal);
        let rendered = self
            .labels
            .iter()
            .map(|(name, label_value)| format!("{name}={label_value}"))
            .collect::<Vec<String>>()
            .join(",");
        journal.push(format!("metric:{rendered}:{value}"));
    }
}

fn record_team_ids(records: &[JsonValue]) -> Vec<String> {
    let mut ids = Vec::with_capacity(records.len());
    for record in records {
        if let Some(team_id) = record.get("team_id").and_then(|value| value.as_str()) {
            ids.push(team_id.to_owned());
        }
    }
    ids
}

fn key_tokens(keys: &[LiteLLMVerificationToken]) -> Vec<String> {
    let mut tokens = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(token) = &key.token {
            tokens.push(token.expose_secret().to_owned());
        }
    }
    tokens
}
