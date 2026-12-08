use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::auth_user_lookup::ports::{
    BudgetResetCalculator, DefaultTeamEnrollment, NoDefaultTeams, PortError,
};
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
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

pub(super) fn auth(fields: &str) -> UserAPIKeyAuth {
    let JsonData::Object(object) = serde_json::from_str(fields).unwrap() else {
        panic!("the caller fixture must be a JSON object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(object)).unwrap()
}

pub(super) fn lookup(store: &PostgresStore) -> UserLookup {
    let enrollment: Arc<dyn DefaultTeamEnrollment> = Arc::new(NoDefaultTeams);
    UserLookup {
        cache: Arc::new(NoCache),
        store: Some(Arc::new(DatabaseUserStore {
            reader: store.clone(),
            writer: store.clone(),
            availability: Arc::new(Availability::default()),
            default_deadline_seconds: f64::INFINITY,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: TaskTracker::new(),
        })),
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: 5,
        budget_reset: Arc::new(UnusedReset),
        enrollment,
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
            .session()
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
    let url = Environment::parse_from(["team-activity-tests"])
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

pub(super) fn user_insert(user_id: &str, teams: &[&str]) -> String {
    format!(
        "INSERT INTO \"LiteLLM_UserTable\" (user_id, teams) VALUES ('{user_id}', {});",
        text_array(teams)
    )
}

fn members_json(roster: &[(&str, &str)]) -> String {
    let members: Vec<String> = roster
        .iter()
        .map(|(user_id, role)| format!("{{\"user_id\":\"{user_id}\",\"role\":\"{role}\"}}"))
        .collect();
    members.join(",")
}

pub(super) fn team_insert(team_id: &str, team_alias: &str, roster: &[(&str, &str)]) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, team_alias, admins, members, members_with_roles, models) VALUES ('{team_id}', '{team_alias}', ARRAY[]::text[], ARRAY[]::text[], '[{}]'::jsonb, ARRAY[]::text[]);",
        members_json(roster)
    )
}

pub(super) fn team_insert_without_alias(team_id: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_TeamTable\" (team_id, admins, members, members_with_roles, models) VALUES ('{team_id}', ARRAY[]::text[], ARRAY[]::text[], '[]'::jsonb, ARRAY[]::text[]);"
    )
}

pub(super) fn roster_update(team_id: &str, roster: &[(&str, &str)]) -> String {
    format!(
        "UPDATE \"LiteLLM_TeamTable\" SET members_with_roles = '[{}]'::jsonb WHERE team_id = '{team_id}';",
        members_json(roster)
    )
}

pub(super) fn permission_update(team_id: &str, permission: &str) -> String {
    format!(
        "UPDATE \"LiteLLM_TeamTable\" SET team_member_permissions = ARRAY['{permission}']::text[] WHERE team_id = '{team_id}';"
    )
}

pub(super) fn token_insert(token: &str, user_id: &str, team_id: &str) -> String {
    format!(
        "INSERT INTO \"LiteLLM_VerificationToken\" (token, user_id, team_id) VALUES ('{token}', '{user_id}', '{team_id}');"
    )
}

pub(super) struct SpendRow<'row> {
    pub(super) request_id: &'row str,
    pub(super) moment: &'row str,
    pub(super) user: Option<&'row str>,
    pub(super) team_id: &'row str,
    pub(super) status: Option<&'row str>,
    pub(super) api_key: &'row str,
    pub(super) spend: &'row str,
    pub(super) prompt_tokens: i32,
    pub(super) completion_tokens: i32,
}

impl<'row> SpendRow<'row> {
    pub(super) const fn success(
        request_id: &'row str,
        moment: &'row str,
        spend: &'row str,
    ) -> Self {
        Self {
            request_id,
            moment,
            user: Some("alice"),
            team_id: "team-red",
            status: Some("success"),
            api_key: "",
            spend,
            prompt_tokens: 1,
            completion_tokens: 1,
        }
    }
}

pub(super) fn spend_insert_basic(
    request_id: &str,
    user: &str,
    team_id: &str,
    spend: &str,
) -> String {
    spend_insert(&SpendRow {
        request_id,
        moment: "2024-01-10 10:00:00",
        user: Some(user),
        team_id,
        status: Some("success"),
        api_key: "",
        spend,
        prompt_tokens: 1,
        completion_tokens: 1,
    })
}

pub(super) fn spend_insert(row: &SpendRow<'_>) -> String {
    let user = row
        .user
        .map_or_else(|| String::from("NULL"), |value| format!("'{value}'"));
    let status = row
        .status
        .map_or_else(|| String::from("NULL"), |value| format!("'{value}'"));
    let total = row.prompt_tokens.saturating_add(row.completion_tokens);
    format!(
        "INSERT INTO \"LiteLLM_SpendLogs\" (request_id, call_type, api_key, \"startTime\", \"endTime\", \"user\", team_id, status, spend, prompt_tokens, completion_tokens, total_tokens) VALUES ('{}', 'acompletion', '{}', '{}', '{}', {}, '{}', {}, {}, {}, {}, {});",
        row.request_id,
        row.api_key,
        row.moment,
        row.moment,
        user,
        row.team_id,
        status,
        row.spend,
        row.prompt_tokens,
        row.completion_tokens,
        total
    )
}
