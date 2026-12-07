use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_base::auth_context::AuthContext;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tower::ServiceExt as _;

use crate::organization_update::error::LegacyError;
use crate::organization_update::http;
use crate::organization_update::state::{
    BudgetWrite, KeyCache, LegacyCaller, NestedBudget, OrganizationAccess, OrganizationTables,
    OrganizationUpdateState,
};
use crate::organization_update::store::PostgresOrganizationTables;

pub(crate) const ACTOR_MISSING: &str =
    "Cannot associate a user_id to this action. Check `/key/info` to validate if 'user_id' is set.";
pub(crate) const ACCESS_DENIED: &str = "You do not have access to this organization";
pub(crate) const DELETE_ROLE: &str = "Only proxy admins can delete organizations";
pub(crate) const DB_NOT_CONNECTED: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
pub(crate) const BUDGET_REFUSED_BODY: &str = r#"{"detail":{"error":"budget refused"}}"#;

// The pinned schema lacks these two pieces; the failure triggers pin the order of each step.
const EXTENSIONS: &str = r#"
ALTER TABLE "LiteLLM_OrganizationTable" ADD COLUMN "object_permission_id" TEXT;
ALTER TABLE "LiteLLM_VerificationToken"
    ADD COLUMN IF NOT EXISTS total_spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    ADD COLUMN IF NOT EXISTS agent_id TEXT,
    ADD COLUMN IF NOT EXISTS project_id TEXT,
    ADD COLUMN IF NOT EXISTS allowed_routes TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS key_type TEXT,
    ADD COLUMN IF NOT EXISTS policies TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS access_group_ids TEXT[],
    ADD COLUMN IF NOT EXISTS budget_fallbacks JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN IF NOT EXISTS object_permission_id TEXT,
    ADD COLUMN IF NOT EXISTS settings_updated_at TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS last_active TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS tpd_limit BIGINT,
    ADD COLUMN IF NOT EXISTS rotation_count INTEGER,
    ADD COLUMN IF NOT EXISTS auto_rotate BOOLEAN,
    ADD COLUMN IF NOT EXISTS rotation_interval TEXT,
    ADD COLUMN IF NOT EXISTS last_rotation_at TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS key_rotation_at TIMESTAMP(3),
    ADD COLUMN IF NOT EXISTS router_settings JSONB,
    ADD COLUMN IF NOT EXISTS budget_limits JSONB;
CREATE TABLE "LiteLLM_ObjectPermissionTable" (
    object_permission_id TEXT NOT NULL,
    mcp_servers TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_tool_permissions JSONB,
    vector_stores TEXT[] DEFAULT ARRAY[]::TEXT[],
    agents TEXT[] DEFAULT ARRAY[]::TEXT[],
    agent_access_groups TEXT[] DEFAULT ARRAY[]::TEXT[],
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_toolsets TEXT[] DEFAULT ARRAY[]::TEXT[],
    blocked_tools TEXT[] DEFAULT ARRAY[]::TEXT[],
    search_tools TEXT[] DEFAULT ARRAY[]::TEXT[],
    mcp_tool_search_enabled BOOLEAN,
    skills TEXT[] DEFAULT ARRAY[]::TEXT[],
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY (object_permission_id)
);
"#;

// a named stage in test_failures makes exactly one write gesture raise, so earlier steps can be read back
const TRIGGERS: &str = r#"
CREATE TABLE test_failures (stage TEXT NOT NULL, target TEXT);
CREATE OR REPLACE FUNCTION test_fail() RETURNS trigger AS $$
DECLARE
    row_json jsonb;
BEGIN
    IF TG_OP = 'DELETE' THEN
        row_json := to_jsonb(OLD);
    ELSE
        row_json := to_jsonb(NEW);
    END IF;
    IF EXISTS (
        SELECT 1 FROM test_failures
        WHERE stage = TG_ARGV[0]
          AND (target IS NULL OR target = row_json ->> 'organization_id')
    ) THEN
        RAISE EXCEPTION 'injected failure at %', TG_ARGV[0];
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_team_delete BEFORE DELETE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_fail('team-delete');
CREATE TRIGGER test_fail_membership_delete BEFORE DELETE ON "LiteLLM_OrganizationMembership" FOR EACH ROW EXECUTE FUNCTION test_fail('membership-delete');
CREATE TRIGGER test_fail_token_delete BEFORE DELETE ON "LiteLLM_VerificationToken" FOR EACH ROW EXECUTE FUNCTION test_fail('token-delete');
CREATE TRIGGER test_fail_organization_delete BEFORE DELETE ON "LiteLLM_OrganizationTable" FOR EACH ROW EXECUTE FUNCTION test_fail('organization-delete');
CREATE TRIGGER test_fail_organization_update BEFORE UPDATE ON "LiteLLM_OrganizationTable" FOR EACH ROW EXECUTE FUNCTION test_fail('organization-update');
CREATE TRIGGER test_fail_budget_update BEFORE UPDATE ON "LiteLLM_BudgetTable" FOR EACH ROW EXECUTE FUNCTION test_fail('budget-update');
CREATE TRIGGER test_fail_permission_insert BEFORE INSERT ON "LiteLLM_ObjectPermissionTable" FOR EACH ROW EXECUTE FUNCTION test_fail('permission-insert');
"#;

const SEED_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, tpm_limit, budget_duration, budget_reset_at, created_by, updated_by) VALUES ($1, 10, 10, '1d', '2026-01-02T00:00:00', 'seed', 'seed')"#;
const SEED_ORGANIZATION_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, metadata, models, created_by, updated_by, object_permission_id) VALUES ($1, $2, $3, to_jsonb($4::text), ARRAY['gpt-4'], 'seed', 'seed', $5)"#;
const SEED_ORGANIZATION_OBJECT_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, metadata, models, created_by, updated_by) VALUES ($1, $2, 'budget-1', $3::jsonb, ARRAY['gpt-4'], 'seed', 'seed')"#;
const SEED_PERMISSION_SQL: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_servers) VALUES ($1, $2)"#;
const SEED_USER_SQL: &str =
    r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email) VALUES ($1, $2)"#;
const SEED_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role) VALUES ($1, $2, 'org_admin')"#;
const SEED_TEAM_SQL: &str =
    r#"INSERT INTO "LiteLLM_TeamTable" (team_id, organization_id) VALUES ($1, $2)"#;
const SEED_TOKEN_SQL: &str =
    r#"INSERT INTO "LiteLLM_VerificationToken" (token, organization_id) VALUES ($1, $2)"#;
const INSERT_FAILURE_SQL: &str = r#"INSERT INTO test_failures (stage, target) VALUES ($1, $2)"#;

const ORGANIZATION_ROW_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationTable" AS t WHERE t."organization_id" = $1"#;
const METADATA_TEXT_SQL: &str =
    r#"SELECT ("metadata" #>> '{}') FROM "LiteLLM_OrganizationTable" WHERE "organization_id" = $1"#;
const BUDGET_ROW_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_BudgetTable" AS t WHERE t."budget_id" = $1"#;
const BUDGET_UPDATED_BY_SQL: &str =
    r#"SELECT "updated_by" FROM "LiteLLM_BudgetTable" WHERE "budget_id" = $1"#;
const PERMISSION_ROW_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_ObjectPermissionTable" AS t WHERE t."object_permission_id" = $1"#;
const PERMISSION_SERVERS_SQL: &str =
    r#"SELECT mcp_servers FROM "LiteLLM_ObjectPermissionTable" ORDER BY object_permission_id"#;
const PERMISSION_COUNT_SQL: &str =
    r#"SELECT count(*)::bigint FROM "LiteLLM_ObjectPermissionTable""#;
const TOKEN_COUNT_SQL: &str = r#"SELECT count(*)::bigint FROM "LiteLLM_VerificationToken""#;
const TOKEN_ORGANIZATIONS_SQL: &str =
    r#"SELECT organization_id FROM "LiteLLM_VerificationToken" ORDER BY token"#;
const USER_EXISTS_SQL: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = $1)"#;
const ORGANIZATION_EXISTS_SQL: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_OrganizationTable" WHERE "organization_id" = $1)"#;
const TEAM_EXISTS_SQL: &str =
    r#"SELECT EXISTS (SELECT 1 FROM "LiteLLM_TeamTable" WHERE "team_id" = $1)"#;
const MEMBERSHIP_COUNT_SQL: &str =
    r#"SELECT count(*)::bigint FROM "LiteLLM_OrganizationMembership""#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
}

impl TestDatabase {
    async fn start() -> Self {
        let url = Environment::parse_from(["b827-organization-update-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            url.as_ref(),
            vec![
                BASELINE.to_owned(),
                EXTENSIONS.to_owned(),
                TRIGGERS.to_owned(),
            ],
        )
        .resolve()
        .await
        .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        Self { fixture, pool }
    }

    #[must_use]
    pub(crate) fn store(&self) -> Arc<PostgresStore> {
        Arc::new(PostgresStore {
            pool: Some(self.pool.clone()),
        })
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    async fn count(&self, sql: &str) -> i64 {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, &[]).await.unwrap().get(0)
    }

    pub(crate) async fn seed_budget(&self, budget_id: &str) {
        self.execute(SEED_BUDGET_SQL, &[&budget_id]).await;
    }

    pub(crate) async fn seed_organization(
        &self,
        organization_id: &str,
        alias: &str,
        metadata: &str,
    ) {
        self.seed_organization_on(organization_id, alias, metadata, "budget-1")
            .await;
    }

    pub(crate) async fn seed_organization_with_permission(
        &self,
        organization_id: &str,
        alias: &str,
        metadata: &str,
        permission_id: &str,
    ) {
        self.execute(
            SEED_ORGANIZATION_SQL,
            &[
                &organization_id,
                &alias,
                &Some("budget-1"),
                &metadata,
                &Some(permission_id),
            ],
        )
        .await;
    }

    pub(crate) async fn seed_organization_on(
        &self,
        organization_id: &str,
        alias: &str,
        metadata: &str,
        budget_id: &str,
    ) {
        self.execute(
            SEED_ORGANIZATION_SQL,
            &[
                &organization_id,
                &alias,
                &budget_id,
                &metadata,
                &Option::<&str>::None,
            ],
        )
        .await;
    }

    // metadata stored the way a Prisma Json column holds an object rather than a jsonify_object string
    pub(crate) async fn seed_organization_object(
        &self,
        organization_id: &str,
        alias: &str,
        metadata: &str,
    ) {
        self.execute(
            SEED_ORGANIZATION_OBJECT_SQL,
            &[&organization_id, &alias, &metadata],
        )
        .await;
    }

    pub(crate) async fn seed_permission(&self, permission_id: &str, servers: &[&str]) {
        self.execute(SEED_PERMISSION_SQL, &[&permission_id, &servers])
            .await;
    }

    pub(crate) async fn seed_user(&self, user_id: &str) {
        self.execute(SEED_USER_SQL, &[&user_id, &Option::<&str>::None])
            .await;
    }

    pub(crate) async fn seed_membership(&self, user_id: &str, organization_id: &str) {
        self.execute(SEED_MEMBERSHIP_SQL, &[&user_id, &organization_id])
            .await;
    }

    pub(crate) async fn seed_team(&self, team_id: &str, organization_id: &str) {
        self.execute(SEED_TEAM_SQL, &[&team_id, &organization_id])
            .await;
    }

    pub(crate) async fn seed_token(&self, token: &str, organization_id: &str) {
        self.execute(SEED_TOKEN_SQL, &[&token, &organization_id])
            .await;
    }

    pub(crate) async fn fail(&self, stage: &str) {
        self.execute(INSERT_FAILURE_SQL, &[&stage, &Option::<&str>::None])
            .await;
    }

    pub(crate) async fn fail_on(&self, stage: &str, target: &str) {
        self.execute(INSERT_FAILURE_SQL, &[&stage, &target]).await;
    }

    pub(crate) async fn organization_row(
        &self,
        organization_id: &str,
    ) -> Option<BTreeMap<String, JsonData>> {
        self.row(ORGANIZATION_ROW_SQL, organization_id).await
    }

    pub(crate) async fn metadata(&self, organization_id: &str) -> JsonData {
        let client = self.pool.get().await.unwrap();
        let text: String = client
            .query_one(METADATA_TEXT_SQL, &[&organization_id])
            .await
            .unwrap()
            .get(0);
        serde_json::from_str(&text).unwrap()
    }

    pub(crate) async fn budget_row(&self, budget_id: &str) -> Option<BTreeMap<String, JsonData>> {
        self.row(BUDGET_ROW_SQL, budget_id).await
    }

    pub(crate) async fn budget_updated_by(&self, budget_id: &str) -> String {
        let client = self.pool.get().await.unwrap();
        client
            .query_one(BUDGET_UPDATED_BY_SQL, &[&budget_id])
            .await
            .unwrap()
            .get(0)
    }

    pub(crate) async fn permission_row(
        &self,
        object_permission_id: &str,
    ) -> Option<BTreeMap<String, JsonData>> {
        self.row(PERMISSION_ROW_SQL, object_permission_id).await
    }

    pub(crate) async fn permission_servers(&self) -> Vec<JsonData> {
        let client = self.pool.get().await.unwrap();
        client
            .query(PERMISSION_SERVERS_SQL, &[])
            .await
            .unwrap()
            .iter()
            .map(|row| {
                let servers: Vec<String> = row.get(0);
                JsonData::Array(servers.into_iter().map(JsonData::String).collect())
            })
            .collect()
    }

    pub(crate) async fn permission_count(&self) -> i64 {
        self.count(PERMISSION_COUNT_SQL).await
    }

    pub(crate) async fn token_count(&self) -> i64 {
        self.count(TOKEN_COUNT_SQL).await
    }

    pub(crate) async fn token_organizations(&self) -> Vec<Option<String>> {
        let client = self.pool.get().await.unwrap();
        client
            .query(TOKEN_ORGANIZATIONS_SQL, &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    pub(crate) async fn membership_count(&self) -> i64 {
        self.count(MEMBERSHIP_COUNT_SQL).await
    }

    pub(crate) async fn organization_exists(&self, organization_id: &str) -> bool {
        self.exists(ORGANIZATION_EXISTS_SQL, organization_id).await
    }

    pub(crate) async fn team_exists(&self, team_id: &str) -> bool {
        self.exists(TEAM_EXISTS_SQL, team_id).await
    }

    pub(crate) async fn user_exists(&self, user_id: &str) -> bool {
        self.exists(USER_EXISTS_SQL, user_id).await
    }

    async fn exists(&self, sql: &str, id: &str) -> bool {
        let client = self.pool.get().await.unwrap();
        client.query_one(sql, &[&id]).await.unwrap().get(0)
    }

    async fn row(&self, sql: &str, id: &str) -> Option<BTreeMap<String, JsonData>> {
        let client = self.pool.get().await.unwrap();
        let row = client.query_opt(sql, &[&id]).await.unwrap()?;
        let text: String = row.get(0);
        let JsonData::Object(fields) = serde_json::from_str(&text).unwrap() else {
            panic!("a stored row is a JSON object");
        };
        Some(fields)
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessOutcome {
    Allow,
    Deny,
}

pub(crate) struct Calls {
    caller: LegacyCaller,
    outcome: AccessOutcome,
    verified: Mutex<Vec<String>>,
}

impl Calls {
    fn new(caller: LegacyCaller, outcome: AccessOutcome) -> Arc<Self> {
        Arc::new(Self {
            caller,
            outcome,
            verified: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn allowing(user_id: &str) -> Arc<Self> {
        Self::new(
            LegacyCaller {
                user_id: Some(user_id.to_owned()),
                user_role: None,
                admin_view: false,
            },
            AccessOutcome::Allow,
        )
    }

    pub(crate) fn denying(user_id: &str) -> Arc<Self> {
        Self::new(
            LegacyCaller {
                user_id: Some(user_id.to_owned()),
                user_role: None,
                admin_view: false,
            },
            AccessOutcome::Deny,
        )
    }

    pub(crate) fn without_actor() -> Arc<Self> {
        Self::new(
            LegacyCaller {
                user_id: None,
                user_role: None,
                admin_view: false,
            },
            AccessOutcome::Deny,
        )
    }

    pub(crate) fn with_role(user_id: &str, role: Option<&str>) -> Arc<Self> {
        Self::new(
            LegacyCaller {
                user_id: Some(user_id.to_owned()),
                user_role: role.map(str::to_owned),
                admin_view: false,
            },
            AccessOutcome::Allow,
        )
    }

    pub(crate) fn verified(&self) -> Vec<String> {
        self.verified.lock().unwrap().clone()
    }
}

#[async_trait]
impl OrganizationAccess for Calls {
    fn caller(&self, _principal: &Principal) -> Result<LegacyCaller, LegacyError> {
        Ok(self.caller.clone())
    }

    async fn verify(
        &self,
        organization_id: &str,
        _caller: &LegacyCaller,
        _store: &PostgresStore,
    ) -> Result<(), LegacyError> {
        self.verified
            .lock()
            .unwrap()
            .push(organization_id.to_owned());
        match self.outcome {
            AccessOutcome::Allow => Ok(()),
            AccessOutcome::Deny => Err(LegacyError::AccessDenied),
        }
    }
}

#[derive(Default)]
pub(crate) struct NestedCalls {
    calls: Mutex<usize>,
}

impl NestedCalls {
    pub(crate) fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl NestedBudget for NestedCalls {
    fn flatten(
        &self,
        raw: BTreeMap<String, JsonData>,
    ) -> Result<BTreeMap<String, JsonData>, LegacyError> {
        let mut calls = self.calls.lock().unwrap();
        *calls = calls.saturating_add(1);
        Ok(raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetMode {
    Accept,
    Refuse,
    Persist,
}

pub(crate) struct RecordingBudget {
    store: Arc<PostgresStore>,
    mode: BudgetMode,
    requests: Mutex<Vec<BTreeMap<String, JsonData>>>,
    subjects: Mutex<Vec<String>>,
}

impl RecordingBudget {
    fn new(store: Arc<PostgresStore>, mode: BudgetMode) -> Arc<Self> {
        Arc::new(Self {
            store,
            mode,
            requests: Mutex::new(Vec::new()),
            subjects: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn requests(&self) -> Vec<BTreeMap<String, JsonData>> {
        self.requests.lock().unwrap().clone()
    }

    pub(crate) fn subjects(&self) -> Vec<String> {
        self.subjects.lock().unwrap().clone()
    }
}

const BUDGET_PORT_SQL: &str =
    r#"UPDATE "LiteLLM_BudgetTable" SET "updated_by" = 'budget-port' WHERE "budget_id" = $1"#;

#[async_trait]
impl BudgetWrite for RecordingBudget {
    async fn update(
        &self,
        principal: &Principal,
        request: BTreeMap<String, JsonData>,
    ) -> Result<(), LegacyError> {
        self.requests.lock().unwrap().push(request.clone());
        self.subjects
            .lock()
            .unwrap()
            .push(principal.subject.clone());
        match self.mode {
            BudgetMode::Accept => Ok(()),
            BudgetMode::Refuse => Err(LegacyError::Budget(Box::new(refusal_response()))),
            BudgetMode::Persist => {
                let Some(JsonData::String(budget_id)) = request.get("budget_id") else {
                    return Err(LegacyError::Budget(Box::new(refusal_response())));
                };
                let session = self
                    .store
                    .session()
                    .await
                    .map_err(|error| LegacyError::Internal(Box::new(error)))?;
                let params: [&(dyn ToSql + Sync); 1] = [budget_id.as_str()];
                session
                    .execute(BUDGET_PORT_SQL, &params)
                    .await
                    .map_err(|error| LegacyError::Internal(Box::new(error)))?;
                Ok(())
            }
        }
    }
}

fn refusal_response() -> Response {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header("content-type", "application/json")
        .body(Body::from(BUDGET_REFUSED_BODY))
        .unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JwtMode {
    Empty,
    Failing,
    Mapped,
}

pub(crate) struct FakeJwt {
    store: Arc<PostgresStore>,
    mode: JwtMode,
    calls: Mutex<Vec<Vec<String>>>,
    token_counts: Mutex<Vec<usize>>,
}

impl FakeJwt {
    fn new(store: Arc<PostgresStore>, mode: JwtMode) -> Arc<Self> {
        Arc::new(Self {
            store,
            mode,
            calls: Mutex::new(Vec::new()),
            token_counts: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn token_counts(&self) -> Vec<usize> {
        self.token_counts.lock().unwrap().clone()
    }
}

fn mapping_failure() -> JwtError {
    JwtError::Lookup(DbLookupError::Database(DbError {
        error_type: ErrorType::Data,
        message: "injected jwt mapping failure".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }))
}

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
        self.calls.lock().unwrap().push(hashed_tokens.to_vec());
        let session = self.store.session().await.map_err(|_| mapping_failure())?;
        let row = session
            .query_one(TOKEN_COUNT_SQL, &[])
            .await
            .map_err(|_| mapping_failure())?;
        let stored: i64 = row.get(0);
        self.token_counts
            .lock()
            .unwrap()
            .push(usize::try_from(stored).unwrap());
        match self.mode {
            JwtMode::Failing => Err(mapping_failure()),
            JwtMode::Empty => Ok(Vec::new()),
            JwtMode::Mapped => Ok(vec![JwtMappingRow {
                token: String::from("jwt-key"),
                jwt_issuer: String::from("iss"),
                jwt_claim_name: String::from("sub"),
                jwt_claim_value: String::from("u1"),
            }]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CacheCall {
    Objects(Vec<String>),
    Mappings(Vec<String>),
}

#[derive(Default)]
pub(crate) struct RecordingCache {
    calls: Mutex<Vec<CacheCall>>,
}

impl RecordingCache {
    pub(crate) fn calls(&self) -> Vec<CacheCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyCache for RecordingCache {
    async fn delete_key_objects(&self, hashed_tokens: &[String]) {
        self.calls
            .lock()
            .unwrap()
            .push(CacheCall::Objects(hashed_tokens.to_vec()));
    }

    async fn evict_mapping_keys(&self, cache_keys: &[String]) {
        self.calls
            .lock()
            .unwrap()
            .push(CacheCall::Mappings(cache_keys.to_vec()));
    }
}

pub(crate) struct Config {
    access: Arc<Calls>,
    budget: BudgetMode,
    jwt: Option<JwtMode>,
}

impl Config {
    pub(crate) fn new(access: Arc<Calls>) -> Self {
        Self {
            access,
            budget: BudgetMode::Accept,
            jwt: None,
        }
    }

    pub(crate) fn budget(mut self, mode: BudgetMode) -> Self {
        self.budget = mode;
        self
    }

    pub(crate) fn jwt(mut self, mode: JwtMode) -> Self {
        self.jwt = Some(mode);
        self
    }
}

pub(crate) struct TestApp {
    database: Option<TestDatabase>,
    state: Arc<OrganizationUpdateState>,
    pub(crate) access: Arc<Calls>,
    pub(crate) budget: Arc<RecordingBudget>,
    pub(crate) cache: Arc<RecordingCache>,
    pub(crate) nested: Arc<NestedCalls>,
    pub(crate) jwt: Option<Arc<FakeJwt>>,
}

impl TestApp {
    pub(crate) async fn start(config: Config) -> Self {
        let database = TestDatabase::start().await;
        let store = database.store();
        Self::assemble(Some(database), Some(Arc::clone(&store)), store, config)
    }

    pub(crate) fn without_database(access: Arc<Calls>) -> Self {
        let store = Arc::new(PostgresStore { pool: None });
        Self::assemble(None, None, store, Config::new(access))
    }

    fn assemble(
        database: Option<TestDatabase>,
        state_database: Option<Arc<PostgresStore>>,
        query_store: Arc<PostgresStore>,
        config: Config,
    ) -> Self {
        let budget = RecordingBudget::new(Arc::clone(&query_store), config.budget);
        let jwt = config
            .jwt
            .map(|mode| FakeJwt::new(Arc::clone(&query_store), mode));
        let cache = Arc::new(RecordingCache::default());
        let nested = Arc::new(NestedCalls::default());
        let access: Arc<dyn OrganizationAccess> = Arc::clone(&config.access);
        let spend_writes: Arc<dyn BudgetWrite> = Arc::clone(&budget);
        let key_objects: Arc<dyn KeyCache> = Arc::clone(&cache);
        let flatten_calls: Arc<dyn NestedBudget> = Arc::clone(&nested);
        let tables: Arc<dyn OrganizationTables> = Arc::new(PostgresOrganizationTables);
        let mapping_source: Option<Arc<dyn JwtMappingSource>> = jwt.as_ref().map(|fake| {
            let source: Arc<dyn JwtMappingSource> = Arc::clone(fake);
            source
        });
        let state = Arc::new(OrganizationUpdateState {
            database: state_database,
            access,
            nested_budget: flatten_calls,
            budget: spend_writes,
            tables,
            jwt: mapping_source,
            key_cache: key_objects,
        });
        Self {
            database,
            state,
            access: config.access,
            budget,
            cache,
            nested,
            jwt,
        }
    }

    pub(crate) fn db(&self) -> &TestDatabase {
        self.database.as_ref().unwrap()
    }

    pub(crate) async fn patch(&self, body: &str) -> Reply {
        self.patch_as(Some(caller("editor")), body).await
    }

    pub(crate) async fn patch_as(&self, caller: Option<AuthContext>, body: &str) -> Reply {
        self.send("PATCH", "/organization/update", caller, body)
            .await
    }

    pub(crate) async fn delete(&self, body: &str) -> Reply {
        self.send(
            "DELETE",
            "/organization/delete",
            Some(caller("editor")),
            body,
        )
        .await
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        caller: Option<AuthContext>,
        body: &str,
    ) -> Reply {
        let mut router = http::mount(Arc::clone(&self.state));
        if let Some(context) = caller {
            router = router.layer(Extension(context));
        }
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        Reply {
            status,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    pub(crate) async fn close(self) {
        if let Some(database) = self.database {
            database.close().await;
        }
    }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) body: String,
}

impl Reply {
    pub(crate) fn object(&self) -> BTreeMap<String, JsonData> {
        let text = &self.body;
        let JsonData::Object(fields) = serde_json::from_str(text).unwrap() else {
            panic!("the response body is a JSON object: {text}");
        };
        fields
    }

    pub(crate) fn array(&self) -> Vec<JsonData> {
        let text = &self.body;
        let JsonData::Array(items) = serde_json::from_str(text).unwrap() else {
            panic!("the response body is a JSON array: {text}");
        };
        items
    }

    pub(crate) fn field(&self, name: &str) -> JsonData {
        self.object()
            .remove(name)
            .unwrap_or_else(|| panic!("the response has no {name}: {body}", body = self.body))
    }

    pub(crate) fn text(&self, name: &str) -> String {
        match self.field(name) {
            JsonData::String(text) => text,
            other @ (JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_)) => {
                panic!("the response field {name} is not text: {other:?}")
            }
        }
    }

    // handler refusals: {"detail": {"error": "..."}} or the 403's {"detail": "..."}
    pub(crate) fn detail(&self) -> String {
        match self.field("detail") {
            JsonData::String(text) => text,
            JsonData::Object(detail) => match detail.get("error") {
                Some(JsonData::String(text)) => text.clone(),
                other => panic!("the error detail names no error: {other:?}"),
            },
            other @ (JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)) => panic!("the error detail is not text: {other:?}"),
        }
    }

    // the shared unhandled boundary: error.message, error.type and no param/code
    pub(crate) fn assert_internal(&self) {
        assert_eq!(
            self.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{}",
            self.body
        );
        let fields = self.object();
        let Some(JsonData::Object(error)) = fields.get("error") else {
            panic!("the response has an error object: {}", self.body);
        };
        let keys: Vec<&str> = error.keys().map(String::as_str).collect();
        assert_eq!(keys, ["message", "type"], "{}", self.body);
        assert_eq!(error["message"], json(r#""Internal server error""#));
        assert_eq!(error["type"], json(r#""internal_server_error""#));
    }
}

pub(crate) fn assert_refused(reply: &Reply, status: u16, message: &str) {
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    assert_eq!(reply.detail(), message);
}

pub(crate) fn caller(user_id: &str) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: user_id.to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn row_organization_id(row: &JsonData) -> String {
    let JsonData::Object(fields) = row else {
        panic!("a returned organization row is an object: {row:?}");
    };
    match fields.get("organization_id") {
        Some(JsonData::String(id)) => id.clone(),
        other => panic!("the returned row has no organization_id: {other:?}"),
    }
}

pub(crate) fn assert_number(value: &JsonData, expected: f64) {
    let JsonData::Number(number) = value else {
        panic!("the value is not a number: {value:?}");
    };
    assert_eq!(number.as_f64().unwrap().to_bits(), expected.to_bits());
}
