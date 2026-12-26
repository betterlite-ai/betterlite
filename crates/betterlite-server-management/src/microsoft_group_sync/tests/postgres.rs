use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, NoDefaultTeams, PortError};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::member_row_write::Settings as MemberSettings;
use betterlite_config::sections::team_create::Settings as LegacyDefaults;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::{Config, NoTls};
use tokio_util::task::TaskTracker;

use crate::member_row_write::fixtures::budgets::FakeBudget;
use crate::microsoft_group_sync::adapter::TeamCreateSsoService;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::proxy_request_contracts::budget::BudgetNewRequest;
use crate::team_create::ports::{TeamCreateAudit, TeamCreateAuditEntry, TeamCreateBackend as _};
use crate::team_create::postgres::PostgresTeamCreate;
use crate::team_create::service::{TeamCreatePorts, TeamCreateSettings};
use crate::team_fields::validation::TeamMetadataValidatorRegistry;
use crate::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use crate::team_member_budgets::error::{BudgetWriteError, TeamMemberBudgetError};
use crate::team_member_budgets::ports::{BudgetIdGenerator, MemberBudgetWrites};

use super::{Peer, Run, failure, page, peer, run_membership};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    store: PostgresStore,
    availability: Availability,
    member_settings: MemberSettings,
}

impl Database {
    async fn open() -> Self {
        let url = Environment::parse_from(["microsoft-group-sync-tests"])
            .url
            .map(SecretString::from);
        let statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a provisioned database");
        let config: Config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .build()
            .expect("the connection pool");
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
            availability: Availability::default(),
            member_settings: MemberSettings {
                max_internal_user_budget: None,
                internal_user_budget_duration: None,
            },
        }
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture
            .close_async()
            .await
            .expect("the database drops");
    }
}

struct NoUsers;

#[async_trait]
impl UserCache for NoUsers {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}

struct NoReset;

impl BudgetResetCalculator for NoReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new(
            "an SSO team create never computes a reset time",
        ))
    }
}

fn user_lookup() -> UserLookup {
    UserLookup {
        cache: Arc::new(NoUsers),
        store: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(NoReset),
        enrollment: Arc::new(NoDefaultTeams),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}

struct UnusedBudgetWrites;

impl UnusedBudgetWrites {
    fn reject() -> TeamMemberBudgetError {
        TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
            detail: String::from("an SSO team create writes no member budget"),
        })
    }
}

#[async_trait]
impl MemberBudgetWrites for UnusedBudgetWrites {
    async fn new_budget(
        &self,
        _request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        Err(Self::reject())
    }

    async fn update_budget(
        &self,
        _request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        Err(Self::reject())
    }
}

struct UnusedIds;

impl BudgetIdGenerator for UnusedIds {
    fn hex(&self) -> String {
        String::from("memberbudgethex")
    }
}

struct DisabledAudit;

impl TeamCreateAudit for DisabledAudit {
    fn is_enabled(&self) -> bool {
        false
    }

    fn schedule(&self, _entry: &TeamCreateAuditEntry<'_>) {}
}

fn cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(String::from(
                "microsoft-group-sync-tests",
            ))),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

struct Fakes {
    users: UserLookup,
    budget: FakeBudget,
    cipher: DbCipher,
    audit: DisabledAudit,
    writes: UnusedBudgetWrites,
    ids: UnusedIds,
}

fn sso_fakes() -> Fakes {
    Fakes {
        users: user_lookup(),
        budget: FakeBudget::resolving(None),
        cipher: cipher(),
        audit: DisabledAudit,
        writes: UnusedBudgetWrites,
        ids: UnusedIds,
    }
}

struct SettingsValues {
    team_limits: TeamLimitSettings,
    legacy: LegacyDefaults,
    budget_reset: BudgetResetSettings,
    metadata_validators: TeamMetadataValidatorRegistry,
    metadata_settings: TeamFieldsSettings,
    zones: TimeZoneDatabase,
    now: DateTime<Utc>,
}

fn settings_values() -> SettingsValues {
    SettingsValues {
        team_limits: TeamLimitSettings::default(),
        legacy: LegacyDefaults::default(),
        budget_reset: BudgetResetSettings::default(),
        metadata_validators: TeamMetadataValidatorRegistry::default(),
        metadata_settings: TeamFieldsSettings::default(),
        zones: TimeZoneDatabase::from_env(),
        now: "2026-01-02T03:04:05Z".parse().expect("a fixed instant"),
    }
}

fn backend_of<'store>(
    database: &'store Database,
    budget: &'store FakeBudget,
) -> PostgresTeamCreate<'store> {
    PostgresTeamCreate {
        store: &database.store,
        reader: &database.store,
        cache: None,
        member_settings: &database.member_settings,
        member_params: None,
        member_budget: budget,
        availability: &database.availability,
        timeout: MEMBER_ADD_TX_TIMEOUT,
    }
}

fn ports_of<'ports>(
    backend: &'ports PostgresTeamCreate<'ports>,
    fakes: &'ports Fakes,
) -> TeamCreatePorts<'ports> {
    TeamCreatePorts {
        backend,
        budget_writes: &fakes.writes,
        budget_ids: &fakes.ids,
        users: &fakes.users,
        cipher: &fakes.cipher,
        audit: &fakes.audit,
    }
}

async fn peer_with_groups_then_failure() -> Peer {
    peer(vec![
        page(r#"{"value":[{"principalType":"Group","principalId":"team-a","principalDisplayName":"Group A"},{"principalType":"Group","principalId":"team-b","principalDisplayName":"Group B"}]}"#),
        failure(502, "<html>bad gateway</html>"),
    ])
    .await
}

async fn run_assigned_membership(base: &str, service: &dyn SsoTeamService) -> Vec<String> {
    run_membership(Run {
        base,
        service_principal_id: Some("sp-1"),
        defaults: None,
        service,
        token: None,
    })
    .await
}

async fn assert_created_teams(
    backend: &PostgresTeamCreate<'_>,
    service: &TeamCreateSsoService<'_, '_>,
) {
    assert!(service.team_exists("team-a").await.unwrap());
    assert!(service.team_exists("team-b").await.unwrap());
    assert!(backend.team_exists("team-a").await.unwrap());
    assert!(backend.team_exists("team-b").await.unwrap());
}

#[tokio::test]
async fn partial_team_writes_survive_a_later_membership_failure() {
    let database = Database::open().await;
    {
        let server = peer_with_groups_then_failure().await;
        let fakes = sso_fakes();
        let values = settings_values();
        let backend = backend_of(&database, &fakes.budget);
        let ports = ports_of(&backend, &fakes);
        let settings = TeamCreateSettings {
            team_limits: &values.team_limits,
            legacy_defaults: &values.legacy,
            budget_reset: &values.budget_reset,
            clocks: ResetClocks {
                reset_now: values.now,
                calendar_now: values.now,
                calendar_timezone: None,
            },
            timezone_database: &values.zones,
            models: None,
            configured: None,
            metadata_validators: &values.metadata_validators,
            metadata_settings: &values.metadata_settings,
            proxy_admin_name: "litellm_proxy_admin",
            now: values.now,
        };
        let service = TeamCreateSsoService {
            ports: &ports,
            settings: &settings,
        };
        let groups = run_assigned_membership(&server.base, &service).await;
        assert!(groups.is_empty());
        assert_eq!(server.handle.seen.lock().unwrap().len(), 2);
        assert_created_teams(&backend, &service).await;
    };
    database.close().await;
}
