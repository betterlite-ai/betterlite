use std::collections::VecDeque;
use std::io;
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
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::BackendError;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_models::decisions::Json;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use jiff::tz::TimeZoneDatabase;
use tracing::Level;
use tracing::subscriber::DefaultGuard;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::bulk_team_removal::caller::RemovalCaller;
use crate::key_events::types::KeyEventCaller;
use crate::member_identity::tables::MemberIdentityTables;
use crate::team_member_delete::audit::DeletedKeyAudit;
use crate::team_member_delete::deletion::MemberDeleteSession;
use crate::team_member_delete::error::MemberDeleteError;
use crate::team_member_delete::membership::MembershipAudit;
use crate::team_member_delete::service::TeamMemberDelete;
use crate::team_member_resets::ports::ResetTeams;
use crate::team_member_writes::add::TeamMemberAdd;
use crate::team_member_writes::audit::CreatedUserAudit;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::MemberAddSession;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::team_org_move::eviction::MembershipCacheEviction;

use super::super::ports::{TeamMembershipAdd, TeamMembershipRemove};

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

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn contents(&self) -> String {
        let bytes = lock(&self.0);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(crate) fn capture(level: Level) -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

pub(crate) struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(crate) struct NoopAuthCache;

#[async_trait]
impl AuthInvalidationCache for NoopAuthCache {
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

    fn delete_sync(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_async(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_pre_call(&self, _key: &str) -> Result<DeferredDelete, InvalidationError> {
        Ok(DeferredDelete::Unqueued)
    }

    fn delete_memory(&self, _key: &str) -> Result<(), BackendError> {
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

pub(crate) struct NoopTransport;

#[async_trait]
impl InvalidationTransport for NoopTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}

pub(crate) struct NoJwt;

#[async_trait]
impl JwtMappingSource for NoJwt {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

pub(crate) struct NoDeletedAudit;

impl DeletedKeyAudit for NoDeletedAudit {
    fn schedule_deleted(
        &self,
        _keys: &[LiteLLMVerificationToken],
        _caller: &KeyEventCaller,
    ) -> Result<(), MemberDeleteError> {
        Ok(())
    }
}

pub(crate) struct NoMembershipAudit;

impl MembershipAudit for NoMembershipAudit {
    fn schedule(&self, _entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError> {
        Ok(())
    }
}

pub(crate) struct NoCreatedAudit;

impl CreatedUserAudit for NoCreatedAudit {
    fn schedule(
        &self,
        _user: &LiteLLMUserTable,
        _caller: &CallerIdentity,
        _admin_name: Option<&str>,
    ) -> Result<(), MemberWriteError> {
        Ok(())
    }
}

pub(crate) struct NoMembershipEviction;

#[async_trait]
impl MembershipCacheEviction for NoMembershipEviction {
    async fn evict_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }
}

pub(crate) struct Fixture {
    pub(crate) access: TeamAccess,
    pub(crate) created_audit: NoCreatedAudit,
    pub(crate) membership_audit: NoMembershipAudit,
    pub(crate) jwt: NoJwt,
    pub(crate) audit: NoDeletedAudit,
    pub(crate) invalidation: AuthInvalidation,
    pub(crate) inflight: MembershipInflight<()>,
    pub(crate) membership_eviction: NoMembershipEviction,
    pub(crate) labels: PrometheusLabelSettings,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

pub(crate) fn fixture() -> Fixture {
    Fixture {
        access: TeamAccess {
            org_roles: Arc::new(NoOrgRoles),
        },
        created_audit: NoCreatedAudit,
        membership_audit: NoMembershipAudit,
        jwt: NoJwt,
        audit: NoDeletedAudit,
        invalidation: AuthInvalidation {
            auth: Arc::new(NoopAuthCache),
            usage: None,
            spend: Arc::new(NoopSpend),
            transport: Arc::new(NoopTransport),
            clock: Arc::new(SystemClock),
            access_group_ttl: 0.0,
        },
        inflight: MembershipInflight::default(),
        membership_eviction: NoMembershipEviction,
        labels: PrometheusLabelSettings::with_defaults(),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::from_env(),
    }
}

impl Fixture {
    pub(crate) fn add_service<'deps>(
        &'deps self,
        identity: &'deps dyn MemberIdentityTables,
        lookup: &'deps dyn ResetTeams,
        session: &'deps dyn MemberAddSession,
    ) -> TeamMemberAdd<'deps, NoOpMetric> {
        TeamMemberAdd {
            session: Some(session),
            identity,
            lookup,
            access: &self.access,
            available_teams: None,
            created_audit: &self.created_audit,
            membership_audit: &self.membership_audit,
            team_cache: &self.invalidation,
            user_cache: &self.invalidation,
            membership_eviction: &self.membership_eviction,
            gauge: None,
            labels: LabelSource::Values {
                settings: &self.labels,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
            reset: &self.reset,
            database: &self.database,
        }
    }

    pub(crate) fn delete_service<'deps>(
        &'deps self,
        session: &'deps dyn MemberDeleteSession,
    ) -> TeamMemberDelete<'deps, NoOpMetric> {
        TeamMemberDelete {
            session: Some(session),
            access: &self.access,
            jwt: &self.jwt,
            audit: &self.audit,
            membership_audit: &self.membership_audit,
            invalidation: &self.invalidation,
            inflight: &self.inflight,
            gauge: None,
            labels: LabelSource::Values {
                settings: &self.labels,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
        }
    }
}

// A scripted add for the batch tests: it records the call, its principal and the scripted outcome.
pub(crate) struct RecordingAdd {
    pub(crate) log: EventLog,
    errors: Mutex<VecDeque<MemberWriteError>>,
}

impl RecordingAdd {
    pub(crate) fn new(log: EventLog, errors: Vec<MemberWriteError>) -> Self {
        Self {
            log,
            errors: Mutex::new(VecDeque::from(errors)),
        }
    }
}

#[async_trait]
impl TeamMembershipAdd for RecordingAdd {
    async fn add_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberWriteError> {
        let caller = RemovalCaller::from_auth(auth).expect("the principal serializes");
        let role = match caller.user_role {
            Some(role) => role.to_string(),
            None => String::new(),
        };
        self.log.push(format!("add:{user_id}:{team_id}:{role}"));
        match lock(&self.errors).pop_front() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

// A scripted remove for the batch tests, recording the call and the scripted outcome.
pub(crate) struct RecordingRemove {
    pub(crate) log: EventLog,
    errors: Mutex<VecDeque<MemberDeleteError>>,
}

impl RecordingRemove {
    pub(crate) fn new(log: EventLog, errors: Vec<MemberDeleteError>) -> Self {
        Self {
            log,
            errors: Mutex::new(VecDeque::from(errors)),
        }
    }
}

#[async_trait]
impl TeamMembershipRemove for RecordingRemove {
    async fn remove_member(
        &self,
        user_id: &str,
        team_id: &str,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError> {
        let caller = RemovalCaller::from_auth(auth).expect("the principal serializes");
        let role = match caller.user_role {
            Some(role) => role.to_string(),
            None => String::new(),
        };
        self.log.push(format!("remove:{user_id}:{team_id}:{role}"));
        match lock(&self.errors).pop_front() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
