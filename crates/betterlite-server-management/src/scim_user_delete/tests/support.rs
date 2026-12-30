use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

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
use betterlite_auth::auth_pubsub::endpoint::{
    AuthPubSub, AuthPubSubSubscription, PubSubMessage, TransportError,
};
use betterlite_auth::auth_pubsub::eviction::{CacheError, LocalEviction};
use betterlite_auth::auth_pubsub::message::Invalidation;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_cache::backend::BackendError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_redis::redis_cache_values::error::RedisCacheValuesError;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Config, NoTls};
use tracing::Level;
use tracing::subscriber::DefaultGuard;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::key_archive::clock::SystemArchiveClock;
use crate::key_events::types::KeyEventCaller;
use crate::scim_access_reconciliation::cleanup::postgres::PostgresScimUserReferences;
use crate::scim_access_reconciliation::key_blocks::ports::AuthStoreKeyEviction;
use crate::scim_access_reconciliation::key_blocks::postgres::PostgresScimKeyRows;
use crate::scim_projections::lookups::ScimLookups;
use crate::scim_user_delete::ScimUserDeletion;
use crate::scim_user_delete::error::ScimUserDeleteError;
use crate::team_member_delete::audit::DeletedKeyAudit;
use crate::team_member_delete::deletion::MemberDeleteSession;
use crate::team_member_delete::error::MemberDeleteError;
use crate::team_member_delete::membership::MembershipAudit;
use crate::team_member_delete::postgres::{MEMBER_TX_TIMEOUT, PostgresMemberDelete};
use crate::team_member_delete::service::TeamMemberDelete;
use crate::team_membership_effects::audit::TeamMembershipAudit;

// the archive table B10129 writes, so an archived key is visible after its row is deleted
const DELETED_TOKENS: &str = r#"CREATE TABLE IF NOT EXISTS "LiteLLM_DeletedVerificationToken" (
    "id" TEXT NOT NULL,
    "token" TEXT NOT NULL,
    "key_name" TEXT,
    "key_alias" TEXT,
    "soft_budget_cooldown" BOOLEAN NOT NULL DEFAULT false,
    "spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "total_spend" DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    "expires" TIMESTAMP(3),
    "models" TEXT[],
    "aliases" JSONB NOT NULL DEFAULT '{}',
    "config" JSONB NOT NULL DEFAULT '{}',
    "user_id" TEXT,
    "team_id" TEXT,
    "agent_id" TEXT,
    "project_id" TEXT,
    "permissions" JSONB NOT NULL DEFAULT '{}',
    "max_parallel_requests" INTEGER,
    "metadata" JSONB NOT NULL DEFAULT '{}',
    "blocked" BOOLEAN,
    "tpm_limit" BIGINT,
    "rpm_limit" BIGINT,
    "tpd_limit" BIGINT,
    "max_budget" DOUBLE PRECISION,
    "budget_duration" TEXT,
    "budget_reset_at" TIMESTAMP(3),
    "allowed_cache_controls" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "allowed_routes" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "key_type" TEXT,
    "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "model_spend" JSONB NOT NULL DEFAULT '{}',
    "model_max_budget" JSONB NOT NULL DEFAULT '{}',
    "budget_fallbacks" JSONB NOT NULL DEFAULT '{}',
    "router_settings" JSONB DEFAULT '{}',
    "budget_id" TEXT,
    "organization_id" TEXT,
    "object_permission_id" TEXT,
    "created_at" TIMESTAMP(3),
    "created_by" TEXT,
    "updated_at" TIMESTAMP(3),
    "updated_by" TEXT,
    "settings_updated_at" TIMESTAMP(3),
    "last_active" TIMESTAMP(3),
    "rotation_count" INTEGER DEFAULT 0,
    "auto_rotate" BOOLEAN DEFAULT false,
    "rotation_interval" TEXT,
    "last_rotation_at" TIMESTAMP(3),
    "key_rotation_at" TIMESTAMP(3),
    "deleted_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "deleted_by" TEXT,
    "deleted_by_api_key" TEXT,
    "litellm_changed_by" TEXT,
    CONSTRAINT "LiteLLM_DeletedVerificationToken_pkey" PRIMARY KEY ("id")
)"#;

// a named stage in test_failures makes one ordered write raise, so the writes before it are read back committed
const TRIGGERS: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_team_update() RETURNS TRIGGER AS $$
BEGIN
    IF NEW."team_id" = 'team-b' AND EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'team-b') THEN
        RAISE EXCEPTION 'injected failure at team-b';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION test_fail_invitation_delete() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'invitations') THEN
        RAISE EXCEPTION 'injected failure at invitations';
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION test_fail_user_delete() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'user') THEN
        RAISE EXCEPTION 'injected failure at user';
    END IF;
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'read-only-user') THEN
        RAISE EXCEPTION 'injected write guard' USING ERRCODE = '25006';
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
CREATE OR REPLACE FUNCTION test_fail_key_update() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'key-block') THEN
        RAISE EXCEPTION 'injected failure at key block';
    END IF;
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'key-connection') THEN
        RAISE EXCEPTION 'injected connection loss' USING ERRCODE = '08006';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_team BEFORE UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_fail_team_update();
CREATE TRIGGER test_fail_invitation BEFORE DELETE ON "LiteLLM_InvitationLink" FOR EACH ROW EXECUTE FUNCTION test_fail_invitation_delete();
CREATE TRIGGER test_fail_user BEFORE DELETE ON "LiteLLM_UserTable" FOR EACH ROW EXECUTE FUNCTION test_fail_user_delete();
CREATE TRIGGER test_fail_key BEFORE UPDATE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION test_fail_key_update();"#;

// the columns the pinned schema leaves nullable are seeded with arrays, and the past updated_at marks any later write
const INSERT_TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members", "admins", "models", "members_with_roles", "updated_at") VALUES ($1, $2, ARRAY[]::TEXT[], ARRAY[]::TEXT[], to_jsonb($3::TEXT), TIMESTAMP '2000-01-01 00:00:00')"#;
const INSERT_USER: &str =
    r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "user_email", "teams") VALUES ($1, $2, $3)"#;
const INSERT_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "team_id", "blocked", "metadata", "models") VALUES ($1, $2, $3, $4, $5::text::jsonb, ARRAY[]::TEXT[])"#;
const INSERT_MEMBERSHIP: &str =
    r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id") VALUES ($1, $2)"#;
const INSERT_INVITATION: &str = r#"INSERT INTO "LiteLLM_InvitationLink" ("id", "user_id", "expires_at", "created_at", "created_by", "updated_at", "updated_by") VALUES ($1, $2, TIMESTAMP '2100-01-01 00:00:00', TIMESTAMP '2000-01-01 00:00:00', $3, TIMESTAMP '2000-01-01 00:00:00', $4)"#;
const INSERT_BUDGET: &str = r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id", "created_by", "updated_by") VALUES ($1, 'test', 'test')"#;
const INSERT_ORGANIZATION: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id", "organization_alias", "budget_id", "created_by", "updated_by") VALUES ($1, $1, $2, 'test', 'test')"#;
const INSERT_ORG_MEMBERSHIP: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" ("user_id", "organization_id") VALUES ($1, $2)"#;
const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;

const SELECT_MEMBERS: &str = r#"SELECT "members" FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_ROSTER: &str =
    r#"SELECT ("members_with_roles" #>> '{}') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_UPDATED: &str = r#"SELECT ("updated_at" > TIMESTAMP '2000-01-01 00:00:00') FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_KEY: &str =
    r#"SELECT "blocked", "metadata"::TEXT FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;
const SELECT_KEY_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_VerificationToken" WHERE "token" = $1)"#;
const SELECT_ARCHIVED: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_DeletedVerificationToken" WHERE "token" = $1)"#;
const SELECT_USER_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = $1)"#;
const SELECT_INVITATION_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_InvitationLink" WHERE "id" = $1)"#;
const SELECT_ORG_MEMBERSHIP_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = $1)"#;
const SELECT_TEAM_MEMBERSHIP_EXISTS: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1)"#;

#[derive(Clone, Default)]
pub(super) struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    pub(super) fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    pub(super) fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(super) fn contents(&self) -> String {
        let bytes = lock(&self.0);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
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

pub(super) fn capture(level: Level) -> (Captured, DefaultGuard) {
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

pub(super) struct NoOrgRoles;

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

pub(super) struct NoopAuthCache;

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

pub(super) struct NoopSpend;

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

pub(super) struct NoopTransport;

#[async_trait]
impl InvalidationTransport for NoopTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, _cache_keys: &[String], _local: &dyn LocalEviction) {}
}

pub(super) struct NoJwt;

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

pub(super) struct NoDeletedAudit;

impl DeletedKeyAudit for NoDeletedAudit {
    fn schedule_deleted(
        &self,
        _keys: &[LiteLLMVerificationToken],
        _caller: &KeyEventCaller,
    ) -> Result<(), MemberDeleteError> {
        Ok(())
    }
}

pub(super) struct NoMembershipAudit;

impl MembershipAudit for NoMembershipAudit {
    fn schedule(&self, _entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError> {
        Ok(())
    }
}

// the recording LocalEviction the last step calls once per cache key
pub(super) struct RecordingEviction {
    pub(super) log: EventLog,
}

impl LocalEviction for RecordingEviction {
    fn apply(&self, invalidation: Invalidation) -> Result<(), CacheError> {
        let cache_key = invalidation.cache_key;
        self.log.push(format!("evict:{cache_key}"));
        Ok(())
    }
}

pub(super) struct NeverSubscription;

impl AuthPubSubSubscription for NeverSubscription {
    fn next_message(
        &mut self,
        _timeout: Duration,
    ) -> impl Future<Output = Result<Option<PubSubMessage>, TransportError>> + Send {
        ready(Ok(None))
    }

    fn close(&mut self) -> impl Future<Output = Result<(), TransportError>> + Send {
        ready(Ok(()))
    }
}

// an AuthPubSub whose publish records the encoded invalidation and returns without awaiting
pub(super) struct RecordingPubSub {
    pub(super) log: EventLog,
}

impl AuthPubSub for RecordingPubSub {
    type Subscription = NeverSubscription;

    fn channel(&self) -> String {
        String::from("scim-user-delete-tests")
    }

    fn publish(&self, message: &str) -> impl Future<Output = Result<(), TransportError>> + Send {
        self.log.push(format!("publish:{message}"));
        ready(Ok(()))
    }

    fn subscribe(&self) -> impl Future<Output = Result<Self::Subscription, TransportError>> + Send {
        ready(Ok(NeverSubscription))
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pool: Pool,
    pub(super) store: PostgresStore,
    log: EventLog,
    pub(super) eviction: RecordingEviction,
    pub(super) pubsub: Arc<RecordingPubSub>,
    pub(super) tasks: PublishTasks,
    pub(super) access: TeamAccess,
    pub(super) jwt: NoJwt,
    pub(super) audit: NoDeletedAudit,
    pub(super) membership_audit: NoMembershipAudit,
    pub(super) invalidation: AuthInvalidation,
    pub(super) inflight: MembershipInflight<()>,
    pub(super) labels: PrometheusLabelSettings,
    pub(super) archive_clock: SystemArchiveClock,
}

impl Harness {
    pub(super) async fn open() -> Self {
        let url = Environment::parse_from(["scim-user-delete-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let mut task = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                DELETED_TOKENS.to_owned(),
                TRIGGERS.to_owned(),
            ],
        );
        let fixture = task.resolve().await.unwrap();
        let config: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(6)
            .build()
            .unwrap();
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self::assemble(fixture, pool, store)
    }

    fn assemble(fixture: PostgresFixture, pool: Pool, store: PostgresStore) -> Self {
        let log = EventLog::default();
        let eviction = RecordingEviction { log: log.clone() };
        let pubsub = Arc::new(RecordingPubSub { log: log.clone() });
        Self {
            fixture,
            pool,
            store,
            log,
            eviction,
            pubsub,
            tasks: PublishTasks::default(),
            access: TeamAccess {
                org_roles: Arc::new(NoOrgRoles),
            },
            jwt: NoJwt,
            audit: NoDeletedAudit,
            membership_audit: NoMembershipAudit,
            invalidation: AuthInvalidation {
                auth: Arc::new(NoopAuthCache),
                usage: None,
                spend: Arc::new(NoopSpend),
                transport: Arc::new(NoopTransport),
                clock: Arc::new(SystemClock),
                access_group_ttl: 0.0,
            },
            inflight: MembershipInflight::default(),
            labels: PrometheusLabelSettings::with_defaults(),
            archive_clock: SystemArchiveClock,
        }
    }

    pub(super) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }

    pub(super) async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, params).await.unwrap().get(0)
    }

    async fn json(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> JsonValue {
        let client = self.pool.get().await.unwrap();
        let text: String = client.query_one(sql, params).await.unwrap().get(0);
        serde_json::from_str(&text).unwrap()
    }

    pub(super) async fn seed_team(&self, team_id: &str, members: &[&str], roster: &str) {
        let stored: Vec<String> = members.iter().map(|member| (*member).to_owned()).collect();
        let params: [&(dyn ToSql + Sync); 3] = [&team_id, &stored, &roster];
        self.exec(INSERT_TEAM, &params).await;
    }

    pub(super) async fn seed_user(&self, user_id: &str, user_email: Option<&str>, teams: &[&str]) {
        let assigned: Vec<String> = teams.iter().map(|team| (*team).to_owned()).collect();
        let params: [&(dyn ToSql + Sync); 3] = [&user_id, &user_email, &assigned];
        self.exec(INSERT_USER, &params).await;
    }

    pub(super) async fn seed_membership(&self, team_id: &str, user_id: &str) {
        self.exec(INSERT_MEMBERSHIP, &[&user_id, &team_id]).await;
    }

    pub(super) async fn seed_key(&self, token: &str, team_id: Option<&str>, user_id: &str) {
        let blocked: Option<bool> = None;
        let metadata = "{}";
        let params: [&(dyn ToSql + Sync); 5] = [&token, &user_id, &team_id, &blocked, &metadata];
        self.exec(INSERT_KEY, &params).await;
    }

    pub(super) async fn seed_admin_blocked_key(&self, token: &str, user_id: &str) {
        let team: Option<&str> = None;
        let blocked = true;
        let metadata = r#"{"reason":"admin"}"#;
        let params: [&(dyn ToSql + Sync); 5] = [&token, &user_id, &team, &blocked, &metadata];
        self.exec(INSERT_KEY, &params).await;
    }

    pub(super) async fn seed_invitation(
        &self,
        id: &str,
        user_id: &str,
        created_by: &str,
        updated_by: &str,
    ) {
        let params: [&(dyn ToSql + Sync); 4] = [&id, &user_id, &created_by, &updated_by];
        self.exec(INSERT_INVITATION, &params).await;
    }

    pub(super) async fn seed_organization(&self, organization_id: &str, user_id: &str) {
        self.exec(INSERT_BUDGET, &[&organization_id]).await;
        self.exec(INSERT_ORGANIZATION, &[&organization_id, &organization_id])
            .await;
        self.exec(INSERT_ORG_MEMBERSHIP, &[&user_id, &organization_id])
            .await;
    }

    pub(super) async fn fail(&self, stage: &str) {
        self.exec(INSERT_FAILURE, &[&stage]).await;
    }

    pub(super) async fn members(&self, team_id: &str) -> Vec<String> {
        let client = self.pool.get().await.unwrap();
        client
            .query_one(SELECT_MEMBERS, &[&team_id])
            .await
            .unwrap()
            .get(0)
    }

    pub(super) async fn roster(&self, team_id: &str) -> Vec<String> {
        let value = self.json(SELECT_ROSTER, &[&team_id]).await;
        roster_identities(&value)
    }

    pub(super) async fn updated_at_moved(&self, team_id: &str) -> bool {
        self.flag(SELECT_UPDATED, &[&team_id]).await
    }

    pub(super) async fn key(&self, token: &str) -> (Option<bool>, JsonValue) {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(SELECT_KEY, &[&token]).await.unwrap();
        let text: String = row.get(1);
        (row.get(0), serde_json::from_str(&text).unwrap())
    }

    pub(super) async fn verification_key_exists(&self, token: &str) -> bool {
        self.flag(SELECT_KEY_EXISTS, &[&token]).await
    }

    pub(super) async fn archived(&self, token: &str) -> bool {
        self.flag(SELECT_ARCHIVED, &[&token]).await
    }

    pub(super) async fn user_exists(&self, user_id: &str) -> bool {
        self.flag(SELECT_USER_EXISTS, &[&user_id]).await
    }

    pub(super) async fn invitation_exists(&self, id: &str) -> bool {
        self.flag(SELECT_INVITATION_EXISTS, &[&id]).await
    }

    pub(super) async fn org_membership_exists(&self, user_id: &str) -> bool {
        self.flag(SELECT_ORG_MEMBERSHIP_EXISTS, &[&user_id]).await
    }

    pub(super) async fn team_membership_exists(&self, user_id: &str) -> bool {
        self.flag(SELECT_TEAM_MEMBERSHIP_EXISTS, &[&user_id]).await
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.log.events()
    }

    // the B1207 service around the real postgres session, with the test fakes for everything outside the database
    fn removal<'deps>(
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

    // one user in every roster shape, a second user to keep, and keys across the teams and outside them
    pub(super) async fn seed_roster(&self) {
        self.seed_user(
            "scim-user-a",
            Some("scim-user-a@example.com"),
            &[
                "missing-team",
                "team-legacy",
                "team-roster",
                "team-both",
                "team-email",
            ],
        )
        .await;
        self.seed_user("scim-user-b", None, &[]).await;
        self.seed_team("team-legacy", &["scim-user-a", "scim-user-b"], "[]")
            .await;
        self.seed_team(
            "team-roster",
            &[],
            r#"[{"user_id":"scim-user-a","role":"user"},{"user_id":"scim-user-b","role":"user"}]"#,
        )
        .await;
        self.seed_team(
            "team-both",
            &["scim-user-a"],
            r#"[{"user_id":"scim-user-a","role":"user"}]"#,
        )
        .await;
        self.seed_team(
            "team-email",
            &[],
            r#"[{"user_email":"scim-user-a@example.com","role":"user"}]"#,
        )
        .await;
        self.seed_membership("team-roster", "scim-user-a").await;
        self.seed_membership("team-both", "scim-user-a").await;
        self.seed_roster_keys().await;
    }

    async fn seed_roster_keys(&self) {
        self.seed_key("key-roster", Some("team-roster"), "scim-user-a")
            .await;
        self.seed_key("key-blocked", None, "scim-user-a").await;
        self.seed_admin_blocked_key("key-admin", "scim-user-a")
            .await;
    }
}

fn roster_identities(value: &JsonValue) -> Vec<String> {
    let entries = value.as_array().cloned().unwrap_or_default();
    entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("user_id")
                .and_then(JsonValue::as_str)
                .or_else(|| entry.get("user_email").and_then(JsonValue::as_str))
                .map(str::to_owned)
        })
        .collect()
}

pub(super) async fn delete_with(
    harness: &Harness,
    store: &PostgresStore,
    user_id: &str,
) -> Result<(), ScimUserDeleteError> {
    let key_rows = PostgresScimKeyRows { store };
    let references = PostgresScimUserReferences { store };
    let key_eviction = AuthStoreKeyEviction {
        invalidation: &harness.invalidation,
    };
    let member_delete = PostgresMemberDelete {
        store: &harness.store,
        clock: &harness.archive_clock,
        timeout: MEMBER_TX_TIMEOUT,
    };
    let members = harness.removal(&member_delete);
    let stores = RoutedStores::writer_only(Arc::new(store.clone()));
    let deletion = ScimUserDeletion {
        lookups: ScimLookups { stores: &stores },
        members: &members,
        keys: &key_rows,
        key_eviction: &key_eviction,
        references: &references,
        eviction: &harness.eviction,
        tasks: &harness.tasks,
        endpoint: Some(&harness.pubsub),
    };
    let outcome = deletion.delete_user(user_id).await;
    if outcome.is_ok() {
        await_publish(harness).await;
    }
    harness.tasks.shutdown().await;
    outcome
}

// evict_and_broadcast spawns the publish into PublishTasks, so the test yields until the message is visible
async fn await_publish(harness: &Harness) {
    for _attempt in 0_u32..1_000_u32 {
        let published = harness
            .events()
            .iter()
            .any(|event| event.starts_with("publish:"));
        if published {
            return;
        }
        yield_now().await;
    }
}

pub(super) async fn delete(harness: &Harness, user_id: &str) -> Result<(), ScimUserDeleteError> {
    delete_with(harness, &harness.store, user_id).await
}
