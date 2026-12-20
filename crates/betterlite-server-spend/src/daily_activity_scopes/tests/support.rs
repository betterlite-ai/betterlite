use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{
    BudgetResetCalculator, DefaultTeamEnrollment, NoDefaultTeams, PortError,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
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

use crate::daily_activity_scopes::query::{EntityQuery, TeamQueryParams, UserQueryParams};

struct NoCache;

#[async_trait]
impl UserCache for NoCache {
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
        0.0_f64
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

pub(super) const fn user_params() -> UserQueryParams {
    UserQueryParams {
        start_date: None,
        end_date: None,
        model: None,
        api_key_hash: None,
        user_id: None,
        timezone: None,
        include_current_utc_day: false,
    }
}

const ABSENT_TEXT: Option<String> = None;

pub(super) const fn team_params() -> TeamQueryParams {
    TeamQueryParams {
        team_ids: ABSENT_TEXT,
        start_date: ABSENT_TEXT,
        end_date: ABSENT_TEXT,
        model: ABSENT_TEXT,
        api_key_hash: ABSENT_TEXT,
        exclude_team_ids: ABSENT_TEXT,
        timezone: None,
    }
}

pub(super) const fn entity_query() -> EntityQuery {
    EntityQuery {
        entity_ids: None,
        exclude_entity_ids: Vec::new(),
        api_key_hash: None,
        start_date: None,
        end_date: None,
        model: None,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
    }
}

pub(super) fn auth(fields: &str) -> UserAPIKeyAuth {
    let JsonData::Object(object) = serde_json::from_str(fields).unwrap() else {
        panic!("the caller fixture must be a JSON object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(object)).unwrap()
}

fn no_cache() -> Arc<dyn UserCache> {
    Arc::new(NoCache)
}

fn unused_reset() -> Arc<dyn BudgetResetCalculator> {
    Arc::new(UnusedReset)
}

fn no_default_teams() -> Arc<dyn DefaultTeamEnrollment> {
    Arc::new(NoDefaultTeams)
}

pub(super) fn lookup() -> UserLookup {
    UserLookup {
        cache: no_cache(),
        store: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: unused_reset(),
        enrollment: no_default_teams(),
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Fixture {
    postgres: PostgresFixture,
    store: PostgresStore,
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

    pub(super) async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        self.postgres.close_async().await.unwrap();
    }
}

async fn provision(url: Option<&SecretString>) -> PostgresFixture {
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    PostgresFixture::provision_with_statements(url, statements)
        .resolve()
        .await
        .unwrap()
}

async fn seed_pool(pool: &Pool, seed: &str) {
    if !seed.is_empty() {
        pool.get().await.unwrap().batch_execute(seed).await.unwrap();
    }
}

pub(super) async fn database(seed: &str) -> Fixture {
    let url = Environment::parse_from(["daily-activity-scopes-tests"])
        .url
        .map(SecretString::from);
    let postgres = provision(url.as_ref()).await;
    let manager = Manager::new(postgres.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    seed_pool(&pool, seed).await;
    Fixture {
        postgres,
        store: PostgresStore { pool: Some(pool) },
        availability: Availability::default(),
    }
}

pub(super) fn team_row(team_id: &str, alias: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, team_alias, members_with_roles) VALUES ('{team_id}', '{alias}', '[]'::jsonb);"
    )
}

pub(super) fn team_row_without_alias(team_id: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, members_with_roles) VALUES ('{team_id}', '[]'::jsonb);"
    )
}
