use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::audit_events::record::AuditLogRecord;

use crate::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use crate::user_bulk_delete::invalidation::{BatchInvalidation, InvalidationFailure};
use crate::user_bulk_delete::rows::OrganizationGrant;
use crate::user_delete::audit::{UserAudit, UserAuditError, UserAuditSubject};
use crate::user_delete::error::UserDeleteError;
use crate::user_delete::session::UserDeleteSession;

use super::audit::{FixedClock, StaticAuditSettings};

#[derive(Clone, Default)]
pub(crate) struct Log {
    entries: Arc<Mutex<Vec<String>>>,
    failure: Arc<Mutex<Option<String>>>,
}

impl Log {
    pub(crate) fn record(&self, entry: String) {
        self.lock().push(entry);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.lock().clone()
    }

    pub(crate) fn fail_at(&self, stage: &str) {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(stage.to_owned());
    }

    pub(crate) fn should_fail(&self, stage: &str) -> bool {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            == Some(stage)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<String>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(crate) struct World {
    pub connected: bool,
    pub users: BTreeMap<String, LiteLLMUserTable>,
    pub teams: BTreeMap<String, LiteLLMTeamTable>,
    pub keys: Vec<LiteLLMVerificationToken>,
    pub caller_org_admins: BTreeMap<String, Vec<String>>,
    pub target_orgs: Vec<OrganizationGrant>,
}

pub(crate) struct FakeSession {
    pub world: World,
    pub log: Log,
}

impl FakeSession {
    pub(crate) fn new(log: &Log) -> Self {
        Self {
            world: World {
                connected: true,
                users: BTreeMap::new(),
                teams: BTreeMap::new(),
                keys: Vec::new(),
                caller_org_admins: BTreeMap::new(),
                target_orgs: Vec::new(),
            },
            log: log.clone(),
        }
    }

    pub(crate) fn with_users(mut self, users: Vec<LiteLLMUserTable>) -> Self {
        for user in users {
            self.world.users.insert(user.user_id.clone(), user);
        }
        self
    }

    pub(crate) fn with_teams(mut self, teams: Vec<LiteLLMTeamTable>) -> Self {
        for team in teams {
            self.world
                .teams
                .insert(team.fields.base.team_id.clone(), team);
        }
        self
    }

    pub(crate) fn with_keys(mut self, keys: Vec<LiteLLMVerificationToken>) -> Self {
        self.world.keys.extend(keys);
        self
    }

    pub(crate) fn with_admin_orgs(mut self, user_id: &str, organization_ids: &[&str]) -> Self {
        let ids = organization_ids
            .iter()
            .map(|organization_id| (*organization_id).to_owned())
            .collect();
        self.world.caller_org_admins.insert(user_id.to_owned(), ids);
        self
    }

    pub(crate) fn with_target_orgs(mut self, grants: Vec<OrganizationGrant>) -> Self {
        self.world.target_orgs.extend(grants);
        self
    }

    fn injected() -> UserDeleteError {
        let source =
            serde_json::from_str::<u8>("not a number").expect_err("the probe is invalid JSON");
        UserDeleteError::Encode(source)
    }

    fn fail(&self, stage: &str) -> Result<(), UserDeleteError> {
        if self.log.should_fail(stage) {
            return Err(Self::injected());
        }
        Ok(())
    }

    fn note(&self, stage: &str, entry: String) -> Result<(), UserDeleteError> {
        self.log.record(entry);
        self.fail(stage)
    }

    fn caller_admin_ids(&self, user_id: &str) -> Vec<String> {
        self.world
            .caller_org_admins
            .get(user_id)
            .cloned()
            .unwrap_or_default()
    }

    fn owned_keys(&self, user_ids: &[String]) -> Vec<LiteLLMVerificationToken> {
        self.world
            .keys
            .iter()
            .filter(|key| {
                key.user_id
                    .as_deref()
                    .is_some_and(|owner| user_ids.iter().any(|user_id| user_id == owner))
            })
            .cloned()
            .collect()
    }

    fn present_users(&self, user_ids: &[String]) -> usize {
        user_ids
            .iter()
            .filter(|user_id| self.world.users.contains_key(*user_id))
            .count()
    }
}

fn joined(ids: &[String]) -> String {
    ids.join(",")
}

fn roster_ids(members: &[Member]) -> String {
    let ids: Vec<&str> = members
        .iter()
        .filter_map(|member| member.base.user_id.as_deref())
        .collect();
    ids.join(",")
}

#[async_trait]
impl UserDeleteSession for FakeSession {
    fn database_connected(&self) -> bool {
        self.world.connected
    }

    async fn org_admin_org_ids(&self, user_id: &str) -> Result<Vec<String>, UserDeleteError> {
        self.note("org_admin_org_ids", format!("org_admin_org_ids:{user_id}"))?;
        Ok(self.caller_admin_ids(user_id))
    }

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserDeleteError> {
        self.note(
            "target_org_memberships",
            format!("target_orgs:{}", joined(user_ids)),
        )?;
        Ok(self.world.target_orgs.clone())
    }

    async fn user_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError> {
        self.log.record(format!("user:{user_id}"));
        self.fail("user_by_id")?;
        Ok(self.world.users.get(user_id).cloned())
    }

    async fn teams_by_ids(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserDeleteError> {
        self.log.record(format!("teams:{}", joined(team_ids)));
        self.fail("teams_by_ids")?;
        let mut teams = Vec::new();
        for team_id in team_ids {
            if let Some(team) = self.world.teams.get(team_id) {
                teams.push(team.clone());
            }
        }
        Ok(teams)
    }

    async fn write_roster(&self, team_id: &str, members: &[Member]) -> Result<(), UserDeleteError> {
        self.log
            .record(format!("roster:{team_id}:{}", roster_ids(members)));
        self.fail("write_roster")
    }

    async fn keys_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserDeleteError> {
        self.note("keys_for_users", format!("keys:{}", joined(user_ids)))?;
        Ok(self.owned_keys(user_ids))
    }

    async fn delete_keys(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.log.record(format!("delete_keys:{}", joined(user_ids)));
        self.fail("delete_keys")
    }

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.log
            .record(format!("delete_invitations:{}", joined(user_ids)));
        self.fail("delete_invitations")
    }

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.log
            .record(format!("delete_org_memberships:{}", joined(user_ids)));
        self.fail("delete_org_memberships")
    }

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.log
            .record(format!("delete_team_memberships:{}", joined(user_ids)));
        self.fail("delete_team_memberships")
    }

    async fn delete_users(&self, user_ids: &[String]) -> Result<u64, UserDeleteError> {
        self.note("delete_users", format!("delete_users:{}", joined(user_ids)))?;
        Ok(u64::try_from(self.present_users(user_ids)).expect("a user count fits u64"))
    }
}

pub(crate) struct RecordingInvalidation {
    pub log: Log,
}

#[async_trait]
impl BatchInvalidation for RecordingInvalidation {
    async fn delete_key_objects(
        &self,
        hashed_tokens: &[String],
    ) -> Result<(), InvalidationFailure> {
        self.log
            .record(format!("key_objects:{}", joined(hashed_tokens)));
        if self.log.should_fail("delete_key_objects") {
            return Err(InvalidationFailure);
        }
        Ok(())
    }

    async fn evict_and_broadcast(&self, cache_keys: &[String]) -> Result<(), InvalidationFailure> {
        self.log.record(format!("evict:{}", joined(cache_keys)));
        if self.log.should_fail("evict_and_broadcast") {
            return Err(InvalidationFailure);
        }
        Ok(())
    }
}

pub(crate) struct RecordingAudit {
    pub log: Log,
    pub enabled: bool,
}

impl RecordingAudit {
    fn record(&self, action: &str, subject: &UserAuditSubject<'_>) {
        self.log.record(format!(
            "{action}:{}:{}",
            subject.user.user_id,
            subject.changed_by.unwrap_or_default()
        ));
    }
}

impl UserAudit for RecordingAudit {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn schedule_created(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError> {
        self.record("audit_created", subject);
        Ok(())
    }

    fn schedule_deleted(&self, subject: &UserAuditSubject<'_>) -> Result<(), UserAuditError> {
        self.record("audit_deleted", subject);
        Ok(())
    }
}

pub(crate) struct FakeJwt;

#[async_trait]
impl JwtMappingSource for FakeJwt {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        let mut mappings = Vec::with_capacity(hashed_tokens.len());
        for token in hashed_tokens {
            mappings.push(JwtMappingRow {
                token: token.clone(),
                jwt_issuer: String::from("issuer-a"),
                jwt_claim_name: String::from("sub"),
                jwt_claim_value: token.clone(),
            });
        }
        Ok(mappings)
    }
}

pub(crate) struct RecordingScheduler {
    pub log: Log,
}

impl KeyAuditScheduler for RecordingScheduler {
    fn schedule(&self, record: AuditLogRecord) {
        self.log.record(format!("key_audit:{}", record.object_id));
    }
}

pub(crate) fn key_event_audit(log: &Log, enabled: bool) -> KeyEventAudit {
    KeyEventAudit {
        settings: Arc::new(StaticAuditSettings { enabled }),
        clock: Arc::new(FixedClock),
        new_id: Arc::new(|| String::from("audit-id")),
        scheduler: Arc::new(RecordingScheduler { log: log.clone() }),
        litellm_proxy_admin_name: Some(String::from("LiteLLM Proxy Admin")),
    }
}

pub(crate) fn grants(entries: &[(&str, &str)]) -> Vec<OrganizationGrant> {
    entries
        .iter()
        .map(|(user_id, organization_id)| OrganizationGrant {
            user_id: (*user_id).to_owned(),
            organization_id: (*organization_id).to_owned(),
            user_role: None,
        })
        .collect()
}
