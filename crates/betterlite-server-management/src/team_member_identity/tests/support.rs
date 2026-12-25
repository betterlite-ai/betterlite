use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::audit::Settings as AuditSettings;
use betterlite_config::sections::audit_events::Settings as SectionSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_db::team_rows::team::TeamBase;
use betterlite_logging::audit::callbacks::{
    AuditLoggerBuildError, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::catalog::CatalogError;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository, AuditRepositoryError,
};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::{DateTime, FixedOffset};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::NamedTempFile;
use tokio_postgres::{Config, NoTls};
use tracing::subscriber::{DefaultGuard, set_default};

use crate::audit::service::{AuditService, AuditServiceDeps};
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::team_callback_policy::error::{ErrorDetail, HttpFailure};
use crate::team_member_identity::audit::MemberAddAudit;
use crate::team_member_identity::error::TeamMemberIdentityError;
use crate::team_member_identity::permissions::{
    AddPermissions, validate_team_member_add_permissions,
};

const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles") VALUES ($1, to_jsonb($2::TEXT))"#;
const SELECT_ROSTER: &str =
    r#"SELECT ("members_with_roles" #>> '{}') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
pub(super) const SET_ROSTER: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = to_jsonb($2::TEXT) WHERE "team_id" = $1"#;

pub(super) fn ids(members: &[Member]) -> Vec<&str> {
    members
        .iter()
        .filter_map(|member| member.base.user_id.as_deref())
        .collect()
}

pub(super) fn member(user_id: Option<&str>, user_email: Option<&str>, role: MemberRole) -> Member {
    Member {
        base: MemberBase {
            user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
        },
        role,
    }
}

pub(super) fn team_caller(user_id: Option<&str>, user_role: Option<UserRole>) -> TeamCaller {
    TeamCaller {
        user_id: user_id.map(str::to_owned),
        user_role,
        team_id: None,
        team_service_account: false,
    }
}

pub(super) fn teams(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

pub(super) fn team_base(
    team_id: &str,
    organization_id: Option<&str>,
    members_with_roles: Vec<Member>,
) -> TeamBase<String> {
    TeamBase {
        team_alias: None,
        team_id: team_id.to_owned(),
        organization_id: organization_id.map(str::to_owned),
        admins: Vec::new(),
        members: Vec::new(),
        members_with_roles,
        team_member_permissions: None,
        metadata: None,
        tpm_limit: None,
        rpm_limit: None,
        tpd_limit: None,
        max_budget: None,
        soft_budget: None,
        budget_duration: None,
        budget_limits: None,
        models: Vec::new(),
        blocked: false,
        router_settings: None,
        access_group_ids: None,
        default_team_member_models: None,
    }
}

pub(super) fn request(
    member: OneOrMany<Member>,
    max_budget_in_team: Option<Decimal>,
    budget_duration: Option<&str>,
    allowed_models: Option<Vec<String>>,
) -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member,
        team_id: "team-1".to_owned(),
        max_budget_in_team,
        budget_duration: budget_duration.map(str::to_owned),
        allowed_models,
    }
}

pub(super) struct FakeOrgRoles {
    admin: Option<(String, String)>,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        let matched = self.admin.as_ref().is_some_and(|(admin, organization)| {
            admin == user_id && organization == organization_id
        });
        Ok(matched)
    }
}

pub(super) fn access(org_admin: Option<(&str, &str)>) -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(FakeOrgRoles {
            admin: org_admin.map(|(user, organization)| (user.to_owned(), organization.to_owned())),
        }),
    }
}

pub(super) async fn permissions(
    access: &TeamAccess,
    team: &TeamBase<String>,
    request: &TeamMemberAddRequest,
    caller: &TeamCaller,
    available_teams: Option<&[String]>,
) -> Result<(), TeamMemberIdentityError> {
    let input = AddPermissions {
        team,
        request,
        caller,
        available_teams,
    };
    validate_team_member_add_permissions(access, &input).await
}

pub(super) fn failure(error: &TeamMemberIdentityError) -> HttpFailure {
    error.failure().expect("the error is an HTTPException")
}

pub(super) fn detail(message: &str) -> ErrorDetail {
    ErrorDetail::Error {
        error: message.to_owned(),
    }
}

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2024-05-06T07:08:09.123+00:00")
            .expect("the fixed clock is a timestamp")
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

// LiteLLM's asyncio.create_task is this spawner: it keeps the future and runs it only when the test says so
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

    pub(super) async fn run_all(&self) {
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
    pub(super) service: Arc<AuditService>,
    pub(super) repository: Arc<RecordingRepository>,
    pub(super) spawner: Arc<KeptSpawner>,
}

impl AuditHarness {
    pub(super) fn task_spawner(&self) -> Arc<dyn AuditTaskSpawner> {
        Arc::<KeptSpawner>::clone(&self.spawner)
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

pub(super) fn audit_caller(user_id: Option<&str>) -> CallerIdentity {
    CallerIdentity {
        user_id: user_id.map(str::to_owned),
        api_key: Some(SecretString::from("sk-test-key".to_owned())),
        metadata: None,
        team_metadata: None,
    }
}

pub(super) fn user_row(user_id: &str, user_email: &str) -> LiteLLMUserTable {
    LiteLLMUserTable {
        user_id: user_id.to_owned(),
        user_alias: None,
        team_id: None,
        sso_user_id: None,
        organization_id: None,
        object_permission_id: None,
        password: None,
        password_reset_required: None,
        last_breach_check_at: None,
        teams: Vec::new(),
        user_role: None,
        max_budget: None,
        spend: Decimal::ZERO,
        user_email: Some(user_email.to_owned()),
        models: Vec::new(),
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        policies: Vec::new(),
        model_spend: OptionalPayload::default(),
        model_max_budget: OptionalPayload::default(),
        created_at: None,
        updated_at: None,
        organization_memberships: None,
        object_permission: None,
    }
}

pub(super) fn add_audit<'entry>(
    updated_users: &'entry [LiteLLMUserTable],
    existing_user_ids: &'entry BTreeSet<String>,
    before_members: &'entry [Member],
    after_members: &'entry [Member],
    caller: &'entry CallerIdentity,
) -> MemberAddAudit<'entry> {
    MemberAddAudit {
        team_id: "team-1",
        team_alias: Some("Test Team"),
        updated_users,
        existing_user_ids,
        before_members,
        after_members,
        caller,
        litellm_proxy_admin_name: Some("test-proxy-admin"),
    }
}

pub(super) fn capture_log() -> (DefaultGuard, NamedTempFile) {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    (set_default(subscriber), log)
}

pub(super) fn logged_text(log: &NamedTempFile) -> String {
    fs::read_to_string(log.path()).unwrap()
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct PostgresHarness {
    fixture: PostgresFixture,
    pub(super) pool: Pool,
    pub(super) store: PostgresStore,
}

impl PostgresHarness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["team-member-identity-tests"])
            .url
            .map(SecretString::from);
        let mut task =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()]);
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
        }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    pub(super) async fn seed_team(&self, team_id: &str, roster: &str) {
        let client = self.pool.get().await.unwrap();
        client
            .execute(INSERT_TEAM, &[&team_id, &roster])
            .await
            .unwrap();
    }

    pub(super) async fn roster(&self, team_id: &str) -> Vec<Member> {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(SELECT_ROSTER, &[&team_id]).await.unwrap();
        let stored: String = row.get(0);
        serde_json::from_str(&stored).unwrap()
    }
}
