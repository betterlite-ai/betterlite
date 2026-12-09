use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_model_patterns::view::DeploymentView;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::audit::Settings as AuditSettings;
use betterlite_config::sections::audit_events::Settings as SectionSettings;
use betterlite_config::sections::auth_cache::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::{JsonData, OrganizationMembership, Timestamp};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::audit::callbacks::{
    AuditLoggerBuildError, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::catalog::CatalogError;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_models::decisions::Json;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository, AuditRepositoryError,
};
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Serialize;
use tokio::task::yield_now;

use crate::audit::service::{AuditService, AuditServiceDeps};
use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_members::error::MemberError;
use crate::organization_read::error::OrganizationReadError;
use crate::organization_read::projection::RawOrganization;
use crate::organization_read::query::OrganizationQuery;
use crate::organization_read::read::OrganizationReadStore;
use crate::team_org_move::audit::{
    TeamUpdateAudit, TeamUpdateAuditError, create_team_update_audit_log,
};
use crate::team_org_move::auto_add::OrganizationMemberAdd;
use crate::team_org_move::eviction::MembershipCacheEviction;
use crate::team_org_move::model_table::{ModelAliasRows, ModelAliasWrite, ModelTableError};
use crate::team_org_move::validate::TeamOrgMoveRouter;

const FIXTURE_TIME: &str = "2026-01-01T00:00:00Z";

pub(super) const ADMIN: &str = "default_user_id";

fn timestamp() -> Timestamp {
    Timestamp::Aware(DateTime::parse_from_rfc3339(FIXTURE_TIME).expect("the fixture timestamp"))
}

#[derive(Serialize)]
struct TeamWire<'row> {
    team_id: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_id: Option<&'row str>,
    models: Vec<String>,
    members_with_roles: &'row [Member],
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "rust_decimal::serde::arbitrary_precision_option"
    )]
    max_budget: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tpm_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rpm_limit: Option<i64>,
}

pub(super) struct TeamFixture<'row> {
    pub team_id: &'row str,
    pub organization_id: Option<&'row str>,
    pub models: Vec<&'row str>,
    pub members: Vec<Member>,
    pub max_budget: Option<Decimal>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
}

impl TeamFixture<'_> {
    pub(super) fn build(&self) -> LiteLLMTeamTable {
        let wire = TeamWire {
            team_id: self.team_id,
            organization_id: self.organization_id,
            models: self
                .models
                .iter()
                .map(|model| (*model).to_owned())
                .collect(),
            members_with_roles: &self.members,
            max_budget: self.max_budget,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
        };
        let value = serde_json::to_value(&wire).expect("the team fixture serializes");
        let data: JsonData = serde_json::from_value(value).expect("the team fixture is JSON data");
        LiteLLMTeamTable::try_from(data).expect("the team fixture decodes")
    }
}

pub(super) const fn team(team_id: &str) -> TeamFixture<'_> {
    TeamFixture {
        team_id,
        organization_id: None,
        models: Vec::new(),
        members: Vec::new(),
        max_budget: None,
        tpm_limit: None,
        rpm_limit: None,
    }
}

pub(super) fn member(user_id: Option<&str>, user_email: Option<&str>) -> Member {
    Member {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role: MemberRole::User,
    }
}

#[derive(Serialize)]
struct BudgetWire {
    budget_id: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        with = "rust_decimal::serde::arbitrary_precision_option"
    )]
    max_budget: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tpm_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rpm_limit: Option<i64>,
}

#[derive(Serialize)]
struct OrganizationWire<'row> {
    organization_id: &'row str,
    organization_alias: &'row str,
    budget_id: String,
    spend: Decimal,
    models: Vec<String>,
    model_spend: BTreeMap<String, JsonData>,
    created_by: &'row str,
    updated_by: &'row str,
    litellm_budget_table: Option<BudgetWire>,
    members: &'row [OrganizationMembership],
    teams: &'row [LiteLLMTeamTable],
    created_at: &'row str,
    updated_at: &'row str,
}

pub(super) struct OrgFixture<'row> {
    pub organization_id: &'row str,
    pub models: Vec<&'row str>,
    pub max_budget: Option<Decimal>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub members: Vec<String>,
    pub teams: Vec<LiteLLMTeamTable>,
}

impl OrgFixture<'_> {
    pub(super) fn build(&self) -> OrganizationTableWithMembers {
        let needs_budget =
            self.max_budget.is_some() || self.tpm_limit.is_some() || self.rpm_limit.is_some();
        let budget = needs_budget.then(|| BudgetWire {
            budget_id: format!("budget-{}", self.organization_id),
            max_budget: self.max_budget,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
        });
        let members: Vec<OrganizationMembership> = self
            .members
            .iter()
            .map(|user_id| membership(user_id, self.organization_id))
            .collect();
        let wire = OrganizationWire {
            organization_id: self.organization_id,
            organization_alias: "Org Under Test",
            budget_id: format!("budget-{}", self.organization_id),
            spend: Decimal::ZERO,
            models: self
                .models
                .iter()
                .map(|model| (*model).to_owned())
                .collect(),
            model_spend: BTreeMap::new(),
            created_by: "system",
            updated_by: "system",
            litellm_budget_table: budget,
            members: &members,
            teams: &self.teams,
            created_at: FIXTURE_TIME,
            updated_at: FIXTURE_TIME,
        };
        let text = serde_json::to_string(&wire).expect("the organization fixture serializes");
        let value: Json = serde_json::from_str(&text).expect("the organization fixture is JSON");
        OrganizationTableWithMembers::from_value(&value).expect("the organization fixture decodes")
    }
}

const EMPTY_ORGANIZATION: OrgFixture<'static> = OrgFixture {
    organization_id: "",
    models: Vec::new(),
    max_budget: None,
    tpm_limit: None,
    rpm_limit: None,
    members: Vec::new(),
    teams: Vec::new(),
};

pub(super) fn organization(organization_id: &'static str) -> OrgFixture<'static> {
    OrgFixture {
        organization_id,
        ..EMPTY_ORGANIZATION
    }
}

fn membership(user_id: &str, organization_id: &str) -> OrganizationMembership {
    OrganizationMembership {
        user_id: user_id.to_owned(),
        organization_id: organization_id.to_owned(),
        user_role: None,
        spend: Decimal::ZERO,
        budget_id: None,
        created_at: timestamp(),
        updated_at: timestamp(),
        user: None,
        litellm_budget_table: None,
        user_email: None,
    }
}

pub(super) struct EmptyRouter {
    pub view: DeploymentView,
    pub aliases: BTreeMap<String, String>,
    pub provider: UnresolvedProviderInference,
}

impl Default for EmptyRouter {
    fn default() -> Self {
        Self {
            view: DeploymentView::default(),
            aliases: BTreeMap::new(),
            provider: UnresolvedProviderInference,
        }
    }
}

impl EmptyRouter {
    pub(super) fn port(&self) -> TeamOrgMoveRouter<'_> {
        TeamOrgMoveRouter {
            view: &self.view,
            global_model_aliases: &self.aliases,
            provider: &self.provider,
        }
    }
}

pub(super) struct FakeOrganizations {
    pub organization: Option<OrganizationTableWithMembers>,
    pub calls: Mutex<Vec<String>>,
}

impl FakeOrganizations {
    pub(super) fn new(organization: Option<OrganizationTableWithMembers>) -> Self {
        Self {
            organization,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: String) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[async_trait]
impl OrganizationReadStore for FakeOrganizations {
    async fn membership_organization_ids(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        self.record(format!("membership:{user_id:?}"));
        Ok(Vec::new())
    }

    async fn find_organizations(
        &self,
        _query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        Ok(Vec::new())
    }

    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        self.record(organization_id.to_owned());
        Ok(self
            .organization
            .as_ref()
            .filter(|row| row.table.organization_id.as_deref() == Some(organization_id))
            .cloned())
    }

    async fn find_organizations_by_ids(
        &self,
        _organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
pub(super) struct RecordingMemberAdd {
    pub calls: Mutex<Vec<(String, String)>>,
    pub fail_for: Vec<String>,
}

impl RecordingMemberAdd {
    pub(super) fn calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl OrganizationMemberAdd for RecordingMemberAdd {
    async fn add_member_to_organization(
        &self,
        organization_id: &str,
        user_id: &str,
    ) -> Result<(), MemberError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((organization_id.to_owned(), user_id.to_owned()));
        if self.fail_for.iter().any(|failed| failed == user_id) {
            return Err(MemberError::OrganizationNotFound(
                organization_id.to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RowEvent {
    Create(ModelAliasWrite),
    Upsert(i64, ModelAliasWrite),
}

pub(super) struct RecordingRows {
    pub events: Mutex<Vec<RowEvent>>,
    pub fail: bool,
    pub next_id: i64,
}

impl Default for RecordingRows {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            fail: false,
            next_id: 7,
        }
    }
}

impl RecordingRows {
    pub(super) fn events(&self) -> Vec<RowEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: RowEvent) -> Result<i64, ModelTableError> {
        if self.fail {
            return Err(ModelTableError::Storage(DbError::NoDbConnected));
        }
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(self.next_id)
    }
}

#[async_trait]
impl ModelAliasRows for RecordingRows {
    async fn create_model_alias(&self, write: &ModelAliasWrite) -> Result<i64, ModelTableError> {
        self.record(RowEvent::Create(write.clone()))
    }

    async fn upsert_model_alias(
        &self,
        model_id: i64,
        write: &ModelAliasWrite,
    ) -> Result<i64, ModelTableError> {
        self.record(RowEvent::Upsert(model_id, write.clone()))
    }
}

#[derive(Default)]
pub(super) struct RecordingEviction {
    pub calls: Mutex<Vec<String>>,
    pub fail_for: Vec<String>,
    pub slow_for: Vec<String>,
}

impl RecordingEviction {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl MembershipCacheEviction for RecordingEviction {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        if self.slow_for.iter().any(|slow| slow == user_id) {
            yield_now().await;
        }
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{user_id}:{team_id}"));
        if self.fail_for.iter().any(|failed| failed == user_id) {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        Ok(())
    }
}

pub(super) struct CacheHarness {
    pub invalidation: AuthInvalidation,
    pub cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
}

pub(super) fn cache_harness() -> CacheHarness {
    let settings = Settings::default();
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    let ordinary = LocalMemoryOps::new(1024, Arc::clone(&clock)).expect("the local memory cache");
    let key_objects = LocalMemoryOps::new(1024, Arc::clone(&clock)).expect("the key memory cache");
    let cache = Arc::new(gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    ));
    let counter_memory = LocalMemoryOps::new(1024, clock).expect("the counter memory cache");
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let cloned_counters = Arc::clone(&counters);
    let usage: Arc<dyn UsageInvalidationCache> = cloned_counters;
    let spend: Arc<dyn SpendCounterCache> = counters;
    let auth: Arc<dyn AuthInvalidationCache> =
        Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(&cache);
    CacheHarness {
        invalidation: AuthInvalidation {
            auth,
            usage: Some(usage),
            spend,
            transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
                tasks: PublishTasks::default(),
                endpoint: None,
            }),
            clock: Arc::new(InvalidationClock),
            access_group_ttl: settings.management_object_ttl,
        },
        cache,
    }
}

pub(super) const NOW: &str = "2024-05-06T07:08:09.123+00:00";

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(NOW).expect("the fixed clock is a timestamp")
    }
}

#[derive(Default)]
pub(super) struct RecordingRepository {
    inserted: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingRepository {
    pub(super) fn inserted(&self) -> Vec<AuditLogRecord> {
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AuditLogRepository for RecordingRepository {
    fn available(&self) -> bool {
        true
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.inserted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

struct NoNamedCallbacks;

impl LoggerResolver for NoNamedCallbacks {
    fn resolve(
        &self,
        _name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(None)
    }
}

impl DedicatedAuditLoggerBuilder for NoNamedCallbacks {
    fn build(&self, _params: &JsonValue) -> Result<Arc<dyn CallbackLogger>, AuditLoggerBuildError> {
        Err(AuditLoggerBuildError::Build {
            source: CatalogError::Init {
                message: "no dedicated audit logger in this test".to_owned(),
            },
        })
    }
}

#[derive(Default)]
pub(super) struct KeptSpawner {
    tasks: Mutex<Vec<AuditCallbackFuture>>,
}

impl KeptSpawner {
    pub(super) fn kept(&self) -> usize {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    async fn run_all(&self) {
        let tasks: Vec<AuditCallbackFuture> = self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        for task in tasks {
            task.await;
        }
    }
}

impl AuditTaskSpawner for KeptSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }
}

pub(super) struct AuditHarness {
    pub service: Arc<AuditService>,
    pub repository: Arc<RecordingRepository>,
    pub spawner: Arc<KeptSpawner>,
}

impl AuditHarness {
    pub(super) fn schedule(&self, entry: &TeamUpdateAudit<'_>) -> Result<(), TeamUpdateAuditError> {
        let spawner: Arc<dyn AuditTaskSpawner> = Arc::<KeptSpawner>::clone(&self.spawner);
        create_team_update_audit_log(&self.service, &spawner, entry)
    }

    pub(super) async fn records(&self) -> Vec<AuditLogRecord> {
        self.spawner.run_all().await;
        self.repository.inserted()
    }
}

fn worker_settings() -> WorkerSettings {
    WorkerSettings {
        max_queue_size: 8,
        concurrency: 1,
        event_timeout: Duration::from_secs(5),
        shutdown_drain: Duration::from_secs(5),
        timeout_summary_window: Duration::from_secs(1),
    }
}

fn audit_settings(store_audit_logs: bool) -> AuditSettings {
    AuditSettings {
        config: SectionSettings {
            store_audit_logs: Some(store_audit_logs),
            store_audit_logs_env: None,
            audit_log_callbacks: Vec::new(),
            s3_audit_callback_params: None,
        },
        audit_log_callbacks_present: false,
    }
}

pub(super) fn audit_harness(store_audit_logs: bool) -> AuditHarness {
    let repository = Arc::new(RecordingRepository::default());
    let delivery = Arc::new(AuditDelivery {
        named: NamedAuditCallbacks {
            resolver: Arc::new(NoNamedCallbacks),
            dedicated: Arc::new(NoNamedCallbacks),
            cache: Mutex::new(BTreeMap::new()),
        },
        worker: LoggingWorker::start(worker_settings()).expect("the delivery worker starts"),
    });
    let service = Arc::new(
        AuditService::start(AuditServiceDeps {
            settings: audit_settings(store_audit_logs),
            callbacks: Vec::new(),
            delivery,
            repository: Arc::<RecordingRepository>::clone(&repository),
            clock: Arc::new(FixedClock),
            new_id: Arc::new(|| "test-audit-id".to_owned()),
            worker_settings: worker_settings(),
        })
        .expect("the audit service starts"),
    );
    AuditHarness {
        service,
        repository,
        spawner: Arc::new(KeptSpawner::default()),
    }
}

pub(super) fn caller(user_id: Option<&str>, metadata: Option<JsonValue>) -> CallerIdentity {
    CallerIdentity {
        user_id: user_id.map(str::to_owned),
        api_key: Some(SecretString::from("sk-test-key".to_owned())),
        metadata,
        team_metadata: None,
    }
}

pub(super) fn patch_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the patch is JSON")
}
