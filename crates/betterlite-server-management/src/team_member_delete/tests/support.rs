use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::BackendError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_models::decisions::Json;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate, MetricValue};
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::super::audit::DeletedKeyAudit;
use super::super::deletion::{
    DeletionOutcome, MemberDeleteSession, MemberDeleteTables, delete_members_from_team,
};
use super::super::error::MemberDeleteError;
use super::super::membership::MembershipAudit;
use super::super::projection::MemberAddress;
use super::super::request::MemberDeleteInput;
use super::super::service::{TeamMemberDelete, TeamMemberDeleteResult};
use crate::key_events::types::KeyEventCaller;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;

#[derive(Clone, Default)]
pub(crate) struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    pub(crate) fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
pub(crate) struct MemoryState {
    pub(crate) teams: BTreeMap<String, LiteLLMTeamTable>,
    pub(crate) locked_rosters: BTreeMap<String, Option<Vec<Member>>>,
    pub(crate) users: BTreeMap<String, LiteLLMUserTable>,
    pub(crate) tokens: BTreeMap<String, LiteLLMVerificationToken>,
    pub(crate) memberships: BTreeSet<(String, String)>,
    pub(crate) fail_archive: bool,
}

pub(crate) struct MemorySession {
    pub(crate) log: EventLog,
    pub(crate) state: Arc<Mutex<MemoryState>>,
}

struct MemoryTables {
    log: EventLog,
    state: Mutex<MemoryState>,
}

impl MemoryTables {
    fn state(&self) -> MutexGuard<'_, MemoryState> {
        lock(&self.state)
    }

    fn exec(&self, event: String) {
        self.log.push(event);
    }
}

#[async_trait]
impl MemberDeleteSession for MemorySession {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, MemberDeleteError> {
        self.log.push(format!("lookup:{team_id}"));
        Ok(lock(&self.state).teams.get(team_id).cloned())
    }

    async fn delete_member(
        &self,
        team_id: &str,
        address: &MemberAddress,
        caller: &CallerIdentity,
        jwt: &dyn JwtMappingSource,
    ) -> Result<DeletionOutcome, MemberDeleteError> {
        let tables = MemoryTables {
            log: self.log.clone(),
            state: Mutex::new(lock(&self.state).clone()),
        };
        let outcome = delete_members_from_team(&tables, team_id, address, caller, jwt).await?;
        *lock(&self.state) = tables
            .state
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(outcome)
    }
}

#[async_trait]
impl MemberDeleteTables for MemoryTables {
    async fn lock_team(&self, team_id: &str) -> Result<(), MemberDeleteError> {
        self.exec(format!("lock:{team_id}"));
        Ok(())
    }

    async fn roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, MemberDeleteError> {
        self.exec(format!("roster:{team_id}"));
        let state = self.state();
        if let Some(override_roster) = state.locked_rosters.get(team_id) {
            return Ok(override_roster.clone());
        }
        Ok(state
            .teams
            .get(team_id)
            .map(|team| team.fields.base.members_with_roles.clone()))
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
        self.exec(format!("users:{}", user_ids.join(";")));
        let state = self.state();
        let found: Vec<LiteLLMUserTable> = user_ids
            .iter()
            .filter_map(|user_id| state.users.get(user_id.as_str()).cloned())
            .collect();
        Ok(found)
    }

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
        self.exec(format!("users-by-email:{email}"));
        let state = self.state();
        Ok(state
            .users
            .values()
            .filter(|user| user.user_email.as_deref() == Some(email))
            .cloned()
            .collect())
    }

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, MemberDeleteError> {
        self.exec(format!("tokens:{}", user_ids.join(",")));
        let state = self.state();
        let mut found = Vec::new();
        for token in state.tokens.values() {
            let Some(owner) = token.user_id.as_deref() else {
                continue;
            };
            if token.team_id.as_deref() == Some(team_id) && user_ids.iter().any(|id| id == owner) {
                found.push(token.clone());
            }
        }
        Ok(found)
    }

    async fn write_roster(&self, team_id: &str, kept: &[Member]) -> Result<(), MemberDeleteError> {
        self.exec(format!("write-roster:{team_id}:{}", kept.len()));
        if let Some(team) = self.state().teams.get_mut(team_id) {
            team.fields.base.members_with_roles = kept.to_vec();
        }
        Ok(())
    }

    async fn write_user_teams(
        &self,
        user_id: &str,
        teams: &[String],
    ) -> Result<(), MemberDeleteError> {
        self.exec(format!("write-teams:{user_id}:{}", teams.join(",")));
        if let Some(user) = self.state().users.get_mut(user_id) {
            user.teams = teams.to_vec();
        }
        Ok(())
    }

    async fn delete_membership(
        &self,
        team_id: &str,
        user_id: &str,
    ) -> Result<(), MemberDeleteError> {
        self.exec(format!("delete-membership:{user_id}"));
        self.state()
            .memberships
            .remove(&(team_id.to_owned(), user_id.to_owned()));
        Ok(())
    }

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &CallerIdentity,
    ) -> Result<(), MemberDeleteError> {
        self.exec(format!("archive:{}", token_list(keys).join(",")));
        if self.state().fail_archive {
            return Err(MemberDeleteError::MissingRow);
        }
        Ok(())
    }

    async fn delete_tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), MemberDeleteError> {
        self.exec(format!("delete-keys:{}", user_ids.join(",")));
        let doomed: Vec<String> = self
            .state()
            .tokens
            .values()
            .filter(|token| {
                token.team_id.as_deref() == Some(team_id)
                    && token
                        .user_id
                        .as_deref()
                        .is_some_and(|user_id| user_ids.iter().any(|id| id == user_id))
            })
            .filter_map(|token| {
                token
                    .token
                    .as_ref()
                    .map(|value| value.expose_secret().to_owned())
            })
            .collect();
        let mut state = self.state();
        for token in doomed {
            state.tokens.remove(&token);
        }
        Ok(())
    }
}

pub(crate) struct OrgAdmins {
    admins: Mutex<BTreeSet<(String, String)>>,
}

#[async_trait]
impl OrgRoles for OrgAdmins {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(lock(&self.admins).contains(&(user_id.to_owned(), organization_id.to_owned())))
    }
}

pub(crate) struct StaticJwt {
    pub(crate) log: EventLog,
    pub(crate) rows: Arc<Mutex<Vec<JwtMappingRow>>>,
}

impl StaticJwt {
    pub(crate) fn add_mapping(
        &self,
        token: &str,
        claim_name: &str,
        claim_value: &str,
        issuer: &str,
    ) {
        lock(&self.rows).push(JwtMappingRow {
            token: token.to_owned(),
            jwt_issuer: issuer.to_owned(),
            jwt_claim_name: claim_name.to_owned(),
            jwt_claim_value: claim_value.to_owned(),
        });
    }
}

#[async_trait]
impl JwtMappingSource for StaticJwt {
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
        self.log
            .push(format!("mappings:{}", hashed_tokens.join(",")));
        Ok(lock(&self.rows)
            .iter()
            .filter(|row| hashed_tokens.contains(&row.token))
            .cloned()
            .collect())
    }
}

pub(crate) struct LogAudit {
    pub(crate) log: EventLog,
    pub(crate) failing: AtomicBool,
}

impl DeletedKeyAudit for LogAudit {
    fn schedule_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &KeyEventCaller,
    ) -> Result<(), MemberDeleteError> {
        if self.failing.load(Relaxed) {
            self.log.push(format!("audit-failed:{}", keys.len()));
            return Err(MemberDeleteError::MissingRow);
        }
        let user = caller.identity.user_id.as_deref().unwrap_or_default();
        for token in token_list(keys) {
            self.log.push(format!("audit:{token}:{user}"));
        }
        Ok(())
    }
}

pub(crate) struct LogMembershipAudit {
    pub(crate) log: EventLog,
}

impl MembershipAudit for LogMembershipAudit {
    fn schedule(&self, entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError> {
        self.log.push(format!(
            "membership-audit:{}:{}->{}",
            entry.team_id,
            entry.before_members.len(),
            entry.after_members.len()
        ));
        Ok(())
    }
}

pub(crate) struct RecordingAuth {
    pub(crate) log: EventLog,
    pub(crate) fail_delete_sync: AtomicBool,
    pub(crate) fail_delete_memory: AtomicBool,
}

fn memory_failure() -> InvalidationError {
    InvalidationError::Memory(Box::new(BackendError::Unsupported("test")))
}

#[async_trait]
impl AuthInvalidationCache for RecordingAuth {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn management_ttl(&self) -> f64 {
        60.0
    }

    async fn write_management(
        &self,
        _key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }

    fn delete_sync(&self, key: &str) -> Result<(), InvalidationError> {
        self.log.push(format!("key-cache:{key}"));
        if self.fail_delete_sync.load(Relaxed) {
            return Err(memory_failure());
        }
        Ok(())
    }

    async fn delete_async(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_pre_call(&self, _key: &str) -> Result<DeferredDelete, InvalidationError> {
        Ok(DeferredDelete::Unqueued)
    }

    fn delete_memory(&self, key: &str) -> Result<(), BackendError> {
        self.log.push(format!("memory:{key}"));
        if self.fail_delete_memory.load(Relaxed) {
            return Err(BackendError::Unsupported("test"));
        }
        Ok(())
    }

    fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub(crate) struct NoopSpend;

#[async_trait]
impl SpendCounterCache for NoopSpend {
    fn redis_handle(&self) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn set_memory(&self, _key: &str, _value: f64, _ttl: f64) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_redis(
        &self,
        _key: &str,
        _value: f64,
        _ttl: f64,
    ) -> Result<(), RedisCacheValuesError> {
        Ok(())
    }

    async fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

pub(crate) struct RecordingTransport {
    pub(crate) log: EventLog,
}

#[async_trait]
impl InvalidationTransport for RecordingTransport {
    async fn publish(&self, cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {
        self.log.push(format!("publish:{cache_key}"));
    }

    async fn evict_and_broadcast(&self, cache_keys: &[String], local: &dyn LocalEviction) {
        for key in cache_keys {
            let invalidation = Invalidation {
                cache_key: key.clone(),
                new_value: None,
                ttl: None,
            };
            let applied = local.apply(invalidation);
            let step = if applied.is_ok() {
                format!("mapping:{key}")
            } else {
                format!("mapping-failed:{key}")
            };
            self.log.push(step);
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogGauge {
    pub(crate) log: EventLog,
    pub(crate) labels: Vec<(String, String)>,
}

impl Collector for LogGauge {
    fn labels(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            log: self.log.clone(),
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
        let rendered = self
            .labels
            .iter()
            .map(|(name, label_value)| format!("{name}={label_value}"))
            .collect::<Vec<String>>()
            .join(",");
        self.log.push(format!("metric:{rendered}:{value}"));
    }
}

pub(crate) struct Fixture {
    pub(crate) log: EventLog,
    pub(crate) session: MemorySession,
    pub(crate) access: TeamAccess,
    pub(crate) jwt: StaticJwt,
    pub(crate) audit: LogAudit,
    pub(crate) membership: LogMembershipAudit,
    pub(crate) auth: Arc<RecordingAuth>,
    pub(crate) invalidation: AuthInvalidation,
    pub(crate) inflight: MembershipInflight<()>,
    pub(crate) gauge: GaugeField<LogGauge>,
    pub(crate) settings: PrometheusLabelSettings,
}

pub(crate) fn fixture() -> Fixture {
    let log = EventLog::default();
    let (auth, invalidation) = auth_and_invalidation(&log);
    let session = MemorySession {
        log: log.clone(),
        state: Arc::new(Mutex::new(MemoryState::default())),
    };
    Fixture {
        audit: LogAudit {
            log: log.clone(),
            failing: AtomicBool::new(false),
        },
        membership: LogMembershipAudit { log: log.clone() },
        session,
        access: TeamAccess {
            org_roles: Arc::new(OrgAdmins {
                admins: Mutex::new(BTreeSet::new()),
            }),
        },
        jwt: StaticJwt {
            log: log.clone(),
            rows: Arc::default(),
        },
        auth,
        invalidation,
        inflight: MembershipInflight::default(),
        gauge: log_gauge(&log),
        settings: PrometheusLabelSettings::with_defaults(),
        log,
    }
}

fn auth_and_invalidation(log: &EventLog) -> (Arc<RecordingAuth>, AuthInvalidation) {
    let auth = Arc::new(RecordingAuth {
        log: log.clone(),
        fail_delete_sync: AtomicBool::new(false),
        fail_delete_memory: AtomicBool::new(false),
    });
    let auth_handle: Arc<RecordingAuth> = Arc::clone(&auth);
    let invalidation = AuthInvalidation {
        auth: auth_handle,
        usage: None,
        spend: Arc::new(NoopSpend),
        transport: Arc::new(RecordingTransport { log: log.clone() }),
        clock: Arc::new(SystemClock),
        access_group_ttl: 0.0,
    };
    (auth, invalidation)
}

fn log_gauge(log: &EventLog) -> GaugeField<LogGauge> {
    GaugeField {
        metric_name: "litellm_team_members_metric",
        supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
        collector: LogGauge {
            log: log.clone(),
            labels: Vec::new(),
        },
    }
}

impl Fixture {
    pub(crate) fn service<'deps>(
        &'deps self,
        session: Option<&'deps dyn MemberDeleteSession>,
    ) -> TeamMemberDelete<'deps, LogGauge> {
        TeamMemberDelete {
            session,
            access: &self.access,
            jwt: &self.jwt,
            audit: Some(&self.audit),
            membership_audit: Some(&self.membership),
            invalidation: &self.invalidation,
            inflight: &self.inflight,
            gauge: Some(&self.gauge),
            labels: LabelSource::Values {
                settings: &self.settings,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
        }
    }

    pub(crate) fn add_team(&self, team: LiteLLMTeamTable) {
        lock(&self.session.state)
            .teams
            .insert(team.fields.base.team_id.clone(), team);
    }

    pub(crate) fn add_user(&self, user: LiteLLMUserTable) {
        lock(&self.session.state)
            .users
            .insert(user.user_id.clone(), user);
    }

    pub(crate) fn add_key(&self, key: LiteLLMVerificationToken) {
        let token = key
            .token
            .as_ref()
            .map(|value| value.expose_secret().to_owned())
            .unwrap_or_default();
        lock(&self.session.state).tokens.insert(token, key);
    }

    pub(crate) fn add_membership(&self, team_id: &str, user_id: &str) {
        lock(&self.session.state)
            .memberships
            .insert((team_id.to_owned(), user_id.to_owned()));
    }

    pub(crate) fn set_locked_roster(&self, team_id: &str, roster: Option<Vec<Member>>) {
        lock(&self.session.state)
            .locked_rosters
            .insert(team_id.to_owned(), roster);
    }

    pub(crate) fn set_fail_archive(&self) {
        lock(&self.session.state).fail_archive = true;
    }

    pub(crate) fn roster(&self, team_id: &str) -> Vec<Member> {
        lock(&self.session.state)
            .teams
            .get(team_id)
            .map(|team| team.fields.base.members_with_roles.clone())
            .unwrap_or_default()
    }

    pub(crate) fn tokens(&self) -> Vec<String> {
        lock(&self.session.state).tokens.keys().cloned().collect()
    }

    pub(crate) fn has_membership(&self, team_id: &str, user_id: &str) -> bool {
        lock(&self.session.state)
            .memberships
            .contains(&(team_id.to_owned(), user_id.to_owned()))
    }

    pub(crate) fn user_teams(&self, user_id: &str) -> Vec<String> {
        lock(&self.session.state)
            .users
            .get(user_id)
            .map(|user| user.teams.clone())
            .unwrap_or_default()
    }

    pub(crate) async fn delete(
        &self,
        input: &MemberDeleteInput,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamMemberDeleteResult, MemberDeleteError> {
        self.service(Some(&self.session))
            .delete_member(input, auth)
            .await
    }
}

pub(crate) fn input(
    team_id: Option<&str>,
    user_id: Option<&str>,
    user_email: Option<&str>,
) -> MemberDeleteInput {
    MemberDeleteInput {
        team_id: team_id.map(str::to_owned),
        user_id: user_id.map(str::to_owned),
        user_email: user_email.map(str::to_owned),
    }
}

#[derive(Serialize)]
struct TeamJson<'row> {
    team_id: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_alias: Option<&'row str>,
    members_with_roles: &'row [Member],
}

#[derive(Serialize)]
struct UserJson<'row> {
    user_id: &'row str,
    user_email: Option<&'row str>,
    teams: &'row [&'row str],
}

#[derive(Serialize)]
struct KeyJson<'row> {
    token: &'row str,
    team_id: &'row str,
    user_id: &'row str,
    key_name: &'row str,
}

#[derive(Serialize)]
struct MemberJson<'row> {
    user_id: Option<&'row str>,
    user_email: Option<&'row str>,
    role: &'row str,
}

fn from_json<T, Source>(source: Source) -> T
where
    T: DeserializeOwned,
    Source: Serialize,
{
    let value = serde_json::to_value(source).unwrap();
    serde_json::from_value(value).unwrap()
}

pub(crate) fn member(user_id: Option<&str>, user_email: Option<&str>) -> Member {
    from_json(MemberJson {
        user_id,
        user_email,
        role: "user",
    })
}

pub(crate) fn admin(user_id: &str) -> Member {
    from_json(MemberJson {
        user_id: Some(user_id),
        user_email: None,
        role: "admin",
    })
}

pub(crate) fn team(team_id: &str, members: &[Member]) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        team_alias: None,
        members_with_roles: members,
    })
}

pub(crate) fn team_with_alias(team_id: &str, alias: &str, members: &[Member]) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        team_alias: Some(alias),
        members_with_roles: members,
    })
}

pub(crate) fn user(user_id: &str, user_email: Option<&str>, teams: &[&str]) -> LiteLLMUserTable {
    from_json(UserJson {
        user_id,
        user_email,
        teams,
    })
}

pub(crate) fn key(token: &str, team_id: &str, user_id: &str) -> LiteLLMVerificationToken {
    from_json(KeyJson {
        token,
        team_id,
        user_id,
        key_name: token,
    })
}

pub(crate) fn token_list(keys: &[LiteLLMVerificationToken]) -> Vec<String> {
    keys.iter()
        .filter_map(|key| {
            key.token
                .as_ref()
                .map(|value| value.expose_secret().to_owned())
        })
        .collect()
}

pub(crate) fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub(crate) fn team_admin(user_id: &str, team_id: &str) -> UserAPIKeyAuth {
    auth(&[
        ("user_id", user_id),
        ("team_id", team_id),
        ("token", "sk-admin-user"),
    ])
}

pub(crate) fn member_auth(user_id: &str) -> UserAPIKeyAuth {
    auth(&[("user_id", user_id), ("token", "sk-user")])
}

fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

pub(crate) fn lines(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

pub(crate) fn assert_step_order(log: &[String], steps: &[&str]) {
    let positions: Vec<usize> = steps
        .iter()
        .map(|step| {
            log.iter()
                .position(|event| event.starts_with(step))
                .unwrap_or_else(|| panic!("no {step} event in {log:?}"))
        })
        .collect();
    assert!(
        positions
            .iter()
            .zip(positions.iter().skip(1))
            .all(|(before, after)| before < after),
        "{log:?}"
    );
}
