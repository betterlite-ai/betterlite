use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{
    BudgetResetCalculator, DefaultTeamEnrollment, NoDefaultTeams, PortError,
};
use betterlite_auth::auth_user_lookup::rows::UserCreateData;
use betterlite_auth::auth_user_lookup::store::{
    DatabaseUserStore, UserStore, UserStoreError, UserStoreResult,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

pub(super) fn auth(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).unwrap() else {
        panic!("a caller fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

struct EmptyCache;

#[async_trait]
impl UserCache for EmptyCache {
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
        0.0
    }
}

struct UnusedReset;

impl BudgetResetCalculator for UnusedReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new(
            "a lookup without upsert never computes a reset time",
        ))
    }
}

fn user_store(store: &PostgresStore) -> Arc<DatabaseUserStore> {
    Arc::new(DatabaseUserStore {
        reader: store.clone(),
        writer: store.clone(),
        availability: Arc::new(Availability::default()),
        default_deadline_seconds: 5.0_f64,
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
    })
}

pub(super) fn lookup_with(store: Arc<dyn UserStore>) -> UserLookup {
    let cache: Arc<dyn UserCache> = Arc::new(EmptyCache);
    let enrollment: Arc<dyn DefaultTeamEnrollment> = Arc::new(NoDefaultTeams);
    UserLookup {
        cache,
        store: Some(store),
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(UnusedReset),
        enrollment,
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}

pub(super) fn user_lookup(store: &PostgresStore) -> UserLookup {
    lookup_with(user_store(store))
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Fixture {
    postgres: PostgresFixture,
    pub(super) store: PostgresStore,
    availability: Availability,
}

impl Fixture {
    pub(super) const fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        }
    }

    pub(super) async fn execute(&self, sql: &str) {
        self.store
            .pool
            .as_ref()
            .unwrap()
            .get()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    pub(super) async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.postgres.close_async().await.unwrap();
    }
}

pub(super) async fn database(seed: &str) -> Fixture {
    let url = Environment::parse_from(["team-lists-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(postgres.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    if !seed.is_empty() {
        pool.get().await.unwrap().batch_execute(seed).await.unwrap();
    }
    Fixture {
        postgres,
        store: PostgresStore { pool: Some(pool) },
        availability: Availability::default(),
    }
}

fn text_array(values: &[&str]) -> String {
    if values.is_empty() {
        return String::from("ARRAY[]::text[]");
    }
    let items: Vec<String> = values.iter().map(|value| format!("'{value}'")).collect();
    format!("ARRAY[{}]::text[]", items.join(","))
}

fn text_array_or_null(values: Option<&[&str]>) -> String {
    match values {
        Some(values) => text_array(values),
        None => String::from("NULL"),
    }
}

pub(super) fn user_insert(user_id: &str, teams: &[&str]) -> String {
    format!(
        "INSERT INTO \"LiteLLM_UserTable\" (user_id, teams) VALUES ('{user_id}', {});",
        text_array(teams)
    )
}

pub(super) fn organization_insert(organization_id: &str) -> String {
    let budget_id = format!("budget-{organization_id}");
    format!(
        "INSERT INTO \"LiteLLM_BudgetTable\" (budget_id, created_by, updated_by) VALUES ('{budget_id}', 'test', 'test');INSERT INTO \"LiteLLM_OrganizationTable\" (organization_id, organization_alias, budget_id, created_by, updated_by) VALUES ('{organization_id}', '{organization_id}', '{budget_id}', 'test', 'test');"
    )
}

pub(super) fn membership_insert(user_id: &str, organization_id: &str, role: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_OrganizationMembership\" (user_id, organization_id, user_role) VALUES ('{user_id}', '{organization_id}', '{role}');"
    )
}

pub(super) fn team_insert(
    team_id: &str,
    team_alias: &str,
    organization_id: Option<&str>,
    roster: &[&str],
    created_at: &str,
) -> String {
    let organization =
        organization_id.map_or_else(|| String::from("NULL"), |org_id| format!("'{org_id}'"));
    let members: Vec<String> = roster
        .iter()
        .map(|user_id| format!("{{\"user_id\":\"{user_id}\",\"role\":\"user\"}}"))
        .collect();
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, team_alias, organization_id, admins, members, members_with_roles, models, created_at) VALUES ('{team_id}', '{team_alias}', {organization}, ARRAY[]::text[], {}, '[{}]'::jsonb, ARRAY[]::text[], '{created_at}');",
        text_array(roster),
        members.join(",")
    )
}

pub(super) fn team_access_groups(team_id: &str, access_group_ids: &[&str]) -> String {
    format!(
        "UPDATE \"LiteLLM_TeamTable\" SET access_group_ids = {} WHERE team_id = '{team_id}';",
        text_array(access_group_ids)
    )
}

pub(super) fn raw_team_insert(
    team_id: &str,
    team_alias: &str,
    roster_json: &str,
    created_at: &str,
) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, team_alias, members_with_roles, created_at) VALUES ('{team_id}', '{team_alias}', '{roster_json}'::jsonb, '{created_at}');"
    )
}

pub(super) fn key_insert(token: &str, team_id: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_VerificationToken\" (token, team_id) VALUES ('{token}', '{team_id}');"
    )
}

pub(super) fn membership_row_insert(user_id: &str, team_id: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamMembership\" (user_id, team_id) VALUES ('{user_id}', '{team_id}');"
    )
}

pub(super) fn access_group_insert(
    access_group_id: &str,
    models: Option<&[&str]>,
    mcp_server_ids: Option<&[&str]>,
    agent_ids: Option<&[&str]>,
) -> String {
    format!(
        "INSERT INTO \"LiteLLM_AccessGroupTable\" (access_group_id, access_group_name, access_model_names, access_mcp_server_ids, access_agent_ids) VALUES ('{access_group_id}', '{access_group_id}', {}, {}, {});",
        text_array_or_null(models),
        text_array_or_null(mcp_server_ids),
        text_array_or_null(agent_ids)
    )
}

pub(super) fn deleted_team_insert(team_id: &str, members: &[&str]) -> String {
    format!(
        "INSERT INTO \"LiteLLM_DeletedTeamTable\" (id, team_id, members) VALUES ('deleted-{team_id}', '{team_id}', {});",
        text_array(members)
    )
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the Error lines the conversion loop writes, captured on the test thread
pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::ERROR)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

// a user store that fails every read, for Lookup failures that must escape
pub(super) struct FailingStore;

#[derive(Debug, thiserror::Error)]
#[error("the user read failed")]
struct ReadFailure;

#[async_trait]
impl UserStore for FailingStore {
    async fn find_by_id(
        &self,
        _user_id: &str,
        _use_writer: bool,
    ) -> UserStoreResult<Option<JsonData>> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn find_by_sso_id(&self, _sso_user_id: &str) -> UserStoreResult<Option<JsonData>> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn find_by_email(&self, _email: &str) -> UserStoreResult<Option<JsonData>> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn create(&self, _data: UserCreateData) -> UserStoreResult<JsonData> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn update_sso_user_id(&self, _user_id: &str, _sso_user_id: &str) -> UserStoreResult<()> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn backfill_null_email(&self, _user_id: &str, _email: &str) -> UserStoreResult<()> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }

    async fn reread_for_backfill(
        &self,
        _user_id: &str,
    ) -> UserStoreResult<Option<LiteLLMUserTable>> {
        Err(UserStoreError::Other(Box::new(ReadFailure)))
    }
}
