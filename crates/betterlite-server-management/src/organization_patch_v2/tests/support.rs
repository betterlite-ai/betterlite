use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;
use tower::ServiceExt as _;

use crate::organization_patch_v2::error::PatchError;
use crate::organization_patch_v2::http;
use crate::organization_patch_v2::state::{
    Clock, OrganizationAccess, OrganizationPatchState, PatchAccessError, PatchCaller, PatchWrites,
};
use crate::organization_patch_v2::store::{PatchWrite, PostgresPatchWrites, RawUpdate};

// Every column the patch, the response includes and the permission upsert read.
const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_BudgetTable" (
    budget_id TEXT NOT NULL,
    soft_budget DOUBLE PRECISION,
    max_budget DOUBLE PRECISION,
    max_parallel_requests BIGINT,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    tpd_limit BIGINT,
    model_max_budget JSONB,
    budget_duration TEXT,
    allowed_models TEXT[] DEFAULT ARRAY[]::TEXT[],
    temp_budget_increase DOUBLE PRECISION,
    temp_budget_expiry TIMESTAMP,
    created_by TEXT,
    updated_by TEXT,
    budget_reset_at TIMESTAMP,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_BudgetTable_pkey" PRIMARY KEY (budget_id),
    CONSTRAINT "budget_under_100" CHECK (max_budget IS NULL OR max_budget < 100)
);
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
    CONSTRAINT "LiteLLM_ObjectPermissionTable_pkey" PRIMARY KEY (object_permission_id),
    CONSTRAINT "no_boom_server" CHECK (mcp_servers IS NULL OR NOT ('boom' = ANY(mcp_servers)))
);
CREATE TABLE "LiteLLM_OrganizationTable" (
    organization_id TEXT NOT NULL,
    organization_alias TEXT NOT NULL,
    budget_id TEXT NOT NULL,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    metadata JSONB DEFAULT '{}'::jsonb,
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    model_spend JSONB DEFAULT '{}'::jsonb,
    created_by TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    object_permission_id TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_OrganizationTable_pkey" PRIMARY KEY (organization_id),
    CONSTRAINT "alias_not_boom" CHECK (organization_alias <> 'boom')
);
CREATE TABLE "LiteLLM_OrganizationMembership" (
    user_id TEXT NOT NULL,
    organization_id TEXT NOT NULL,
    user_role TEXT,
    spend DOUBLE PRECISION DEFAULT 0.0,
    budget_id TEXT,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "LiteLLM_OrganizationMembership_pkey" PRIMARY KEY (user_id, organization_id)
);
CREATE TABLE "LiteLLM_TeamTable" (
    team_id TEXT NOT NULL,
    team_alias TEXT,
    organization_id TEXT,
    object_permission_id TEXT,
    admins TEXT[] DEFAULT ARRAY[]::TEXT[],
    members TEXT[] DEFAULT ARRAY[]::TEXT[],
    members_with_roles JSONB DEFAULT '{}'::jsonb,
    metadata JSONB DEFAULT '{}'::jsonb,
    max_budget DOUBLE PRECISION,
    soft_budget DOUBLE PRECISION,
    spend DOUBLE PRECISION DEFAULT 0.0,
    models TEXT[] DEFAULT ARRAY[]::TEXT[],
    max_parallel_requests BIGINT,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    tpd_limit BIGINT,
    budget_duration TEXT,
    budget_reset_at TIMESTAMP,
    blocked BOOLEAN DEFAULT FALSE,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    model_spend JSONB DEFAULT '{}'::jsonb,
    model_max_budget JSONB DEFAULT '{}'::jsonb,
    router_settings JSONB DEFAULT '{}'::jsonb,
    team_member_permissions TEXT[] DEFAULT ARRAY[]::TEXT[],
    access_group_ids TEXT[] DEFAULT ARRAY[]::TEXT[],
    policies TEXT[] DEFAULT ARRAY[]::TEXT[],
    default_team_member_models TEXT[] DEFAULT ARRAY[]::TEXT[],
    budget_limits JSONB,
    model_id BIGINT,
    allow_team_guardrail_config BOOLEAN DEFAULT FALSE,
    CONSTRAINT "LiteLLM_TeamTable_pkey" PRIMARY KEY (team_id)
);
CREATE TABLE write_log (
    seq BIGSERIAL PRIMARY KEY,
    table_name TEXT NOT NULL,
    op TEXT NOT NULL
);
CREATE FUNCTION log_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO write_log (table_name, op) VALUES (TG_TABLE_NAME, TG_OP);
    RETURN NEW;
END
$$;
CREATE TRIGGER log_permission AFTER INSERT OR UPDATE ON "LiteLLM_ObjectPermissionTable" FOR EACH ROW EXECUTE FUNCTION log_write();
CREATE TRIGGER log_budget AFTER INSERT OR UPDATE ON "LiteLLM_BudgetTable" FOR EACH ROW EXECUTE FUNCTION log_write();
CREATE TRIGGER log_organization AFTER INSERT OR UPDATE ON "LiteLLM_OrganizationTable" FOR EACH ROW EXECUTE FUNCTION log_write();
"#;

const ORGANIZATION_ROW_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_OrganizationTable" AS t WHERE t."organization_id" = $1"#;
const BUDGET_ROW_SQL: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_BudgetTable" AS t WHERE t."budget_id" = $1"#;
const PERMISSION_ROW_SQL: &str = r#"SELECT row_to_json(t)::text FROM "LiteLLM_ObjectPermissionTable" AS t WHERE t."object_permission_id" = $1"#;
const PERMISSION_COUNT_SQL: &str =
    r#"SELECT count(*)::bigint FROM "LiteLLM_ObjectPermissionTable""#;
const WRITE_LOG_SQL: &str = "SELECT table_name FROM write_log ORDER BY seq";
const CLEAR_WRITE_LOG_SQL: &str = "DELETE FROM write_log";
const SEED_BUDGET_SQL: &str = r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id, max_budget, tpm_limit, budget_duration, budget_reset_at, created_by, updated_by) VALUES ($1, $2, 10, '1d', '2026-01-02T00:00:00', 'seed', 'seed')"#;
const SEED_ORGANIZATION_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, metadata, models, created_by, updated_by, object_permission_id) VALUES ($1, $2, 'budget-1', '{"a":1}'::jsonb, ARRAY['gpt-4'], 'seed', 'seed', $3)"#;
const SEED_ORPHAN_ORGANIZATION_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id, organization_alias, budget_id, metadata, models, created_by, updated_by) VALUES ($1, 'existing', 'gone', '{"a":1}'::jsonb, ARRAY['gpt-4'], 'seed', 'seed')"#;
const SEED_PERMISSION_SQL: &str = r#"INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_servers) VALUES ($1, $2)"#;
const SEED_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" (user_id, organization_id, user_role) VALUES ($1, $2, 'org_admin')"#;
const SEED_TEAM_SQL: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, organization_id, metadata) VALUES ($1, $2, to_jsonb($3::text))"#;
const SET_METADATA_SQL: &str = r#"UPDATE "LiteLLM_OrganizationTable" SET metadata = to_jsonb($2::text) WHERE organization_id = $1"#;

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
        let url = Environment::parse_from(["b2342-organization-patch-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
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

    pub(crate) async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.pool.get().await.unwrap();
        client.execute(sql, params).await.unwrap();
    }

    pub(crate) async fn seed_organization(
        &self,
        organization_id: &str,
        alias: &str,
        permission: Option<&str>,
    ) {
        self.execute(
            SEED_ORGANIZATION_SQL,
            &[&organization_id, &alias, &permission],
        )
        .await;
    }

    pub(crate) async fn seed_orphan_organization(&self, organization_id: &str) {
        self.execute(SEED_ORPHAN_ORGANIZATION_SQL, &[&organization_id])
            .await;
    }

    pub(crate) async fn seed_budget(&self, budget_id: &str, max_budget: f64) {
        self.execute(SEED_BUDGET_SQL, &[&budget_id, &max_budget])
            .await;
    }

    pub(crate) async fn seed_permission(&self, permission_id: &str, servers: &[&str]) {
        let list: Vec<&str> = servers.to_vec();
        self.execute(SEED_PERMISSION_SQL, &[&permission_id, &list])
            .await;
    }

    pub(crate) async fn seed_membership(&self, user_id: &str, organization_id: &str) {
        self.execute(SEED_MEMBERSHIP_SQL, &[&user_id, &organization_id])
            .await;
    }

    // metadata is stored as JSON text, the way a jsonify_object write leaves it
    pub(crate) async fn seed_team(&self, team_id: &str, organization_id: &str, metadata: &str) {
        self.execute(SEED_TEAM_SQL, &[&team_id, &organization_id, &metadata])
            .await;
    }

    pub(crate) async fn set_metadata_text(&self, organization_id: &str, text: &str) {
        self.execute(SET_METADATA_SQL, &[&organization_id, &text])
            .await;
    }

    pub(crate) async fn organization_row(
        &self,
        organization_id: &str,
    ) -> Option<BTreeMap<String, JsonData>> {
        self.row(ORGANIZATION_ROW_SQL, organization_id).await
    }

    pub(crate) async fn budget_row(&self, budget_id: &str) -> Option<BTreeMap<String, JsonData>> {
        self.row(BUDGET_ROW_SQL, budget_id).await
    }

    pub(crate) async fn permission_row(
        &self,
        permission_id: &str,
    ) -> Option<BTreeMap<String, JsonData>> {
        self.row(PERMISSION_ROW_SQL, permission_id).await
    }

    pub(crate) async fn permission_count(&self) -> i64 {
        let client = self.pool.get().await.unwrap();
        client
            .query_one(PERMISSION_COUNT_SQL, &[])
            .await
            .unwrap()
            .get(0)
    }

    pub(crate) async fn write_log(&self) -> Vec<String> {
        let client = self.pool.get().await.unwrap();
        let rows = client.query(WRITE_LOG_SQL, &[]).await.unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }

    pub(crate) async fn clear_write_log(&self) {
        self.execute(CLEAR_WRITE_LOG_SQL, &[]).await;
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
    patch_caller: PatchCaller,
    outcome: AccessOutcome,
    verified: Mutex<Vec<String>>,
}

impl Calls {
    fn new(user_id: Option<&str>, outcome: AccessOutcome) -> Arc<Self> {
        Arc::new(Self {
            patch_caller: PatchCaller {
                user_id: user_id.map(str::to_owned),
                admin_view: false,
            },
            outcome,
            verified: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn allowing(user_id: &str) -> Arc<Self> {
        Self::new(Some(user_id), AccessOutcome::Allow)
    }

    pub(crate) fn denying(user_id: &str) -> Arc<Self> {
        Self::new(Some(user_id), AccessOutcome::Deny)
    }

    pub(crate) fn without_actor() -> Arc<Self> {
        Self::new(None, AccessOutcome::Deny)
    }

    pub(crate) fn verified(&self) -> Vec<String> {
        self.verified.lock().unwrap().clone()
    }
}

#[async_trait]
impl OrganizationAccess for Calls {
    fn caller(&self, _principal: &Principal) -> Result<PatchCaller, PatchAccessError> {
        Ok(self.patch_caller.clone())
    }

    async fn verify(
        &self,
        organization_id: &str,
        _caller: &PatchCaller,
        _store: &PostgresStore,
    ) -> Result<(), PatchAccessError> {
        self.verified
            .lock()
            .unwrap()
            .push(organization_id.to_owned());
        match self.outcome {
            AccessOutcome::Allow => Ok(()),
            AccessOutcome::Deny => Err(PatchAccessError::Denied),
        }
    }
}

// the transaction step must never open for a request that validation or scope rejects
pub(crate) struct UnusedWrites;

#[async_trait]
impl PatchWrites for UnusedWrites {
    async fn apply(
        &self,
        _store: &PostgresStore,
        _write: &PatchWrite,
    ) -> Result<RawUpdate, PatchError> {
        panic!("the patch must not reach the transaction")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Observation {
    pub permission_record: Option<BTreeMap<String, JsonData>>,
    pub organization_write: BTreeMap<String, JsonData>,
    pub budget_write: Option<BTreeMap<String, JsonData>>,
    pub stored_servers: Vec<String>,
}

pub(crate) struct InspectingWrites {
    observation: Mutex<Option<Observation>>,
}

impl InspectingWrites {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            observation: Mutex::new(None),
        })
    }

    pub(crate) fn take(&self) -> Observation {
        self.observation.lock().unwrap().take().unwrap()
    }
}

#[async_trait]
impl PatchWrites for InspectingWrites {
    async fn apply(
        &self,
        store: &PostgresStore,
        write: &PatchWrite,
    ) -> Result<RawUpdate, PatchError> {
        // the prepared record exists, and the stored row has not been touched yet
        let stored_servers = stored_servers(store, "perm-1").await;
        let observation = Observation {
            permission_record: write.permission_record.clone(),
            organization_write: write.organization_write.clone(),
            budget_write: write.budget_write.clone(),
            stored_servers,
        };
        *self.observation.lock().unwrap() = Some(observation);
        Err(PatchError::OrganizationVanished)
    }
}

async fn stored_servers(store: &PostgresStore, permission_id: &str) -> Vec<String> {
    let client = store.session().await.unwrap();
    let row = client
        .query_opt(
            r#"SELECT mcp_servers FROM "LiteLLM_ObjectPermissionTable" WHERE object_permission_id = $1"#,
            &[&permission_id],
        )
        .await
        .unwrap();
    row.map_or_else(Vec::new, |stored| stored.get(0))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
}

fn patch_state(
    database: Option<Arc<PostgresStore>>,
    access: Arc<dyn OrganizationAccess>,
    writes: Arc<dyn PatchWrites>,
) -> OrganizationPatchState {
    OrganizationPatchState {
        database: database.map(RoutedStores::writer_only),
        access,
        writes,
        budget_reset: BudgetResetSettings::default(),
        timezone_database: TimeZoneDatabase::from_env(),
        clock: Arc::new(FixedClock),
    }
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

pub(crate) struct TestApp {
    database: Option<TestDatabase>,
    state: Arc<OrganizationPatchState>,
}

impl TestApp {
    pub(crate) async fn start() -> Self {
        Self::start_with(Calls::allowing("editor"), Arc::new(PostgresPatchWrites)).await
    }

    pub(crate) async fn start_with(
        access: Arc<dyn OrganizationAccess>,
        writes: Arc<dyn PatchWrites>,
    ) -> Self {
        let database = TestDatabase::start().await;
        let state = patch_state(Some(database.store()), access, writes);
        Self {
            database: Some(database),
            state: Arc::new(state),
        }
    }

    pub(crate) fn without_database(access: Arc<dyn OrganizationAccess>) -> Self {
        Self {
            database: None,
            state: Arc::new(patch_state(None, access, Arc::new(UnusedWrites))),
        }
    }

    // a connected store with no pool: the route passes the connection check but cannot query
    pub(crate) fn with_unwired_store(access: Arc<dyn OrganizationAccess>) -> Self {
        let store = Arc::new(PostgresStore { pool: None });
        Self {
            database: None,
            state: Arc::new(patch_state(Some(store), access, Arc::new(UnusedWrites))),
        }
    }

    pub(crate) fn db(&self) -> &TestDatabase {
        self.database.as_ref().unwrap()
    }

    pub(crate) async fn patch(
        &self,
        caller: Option<AuthContext>,
        organization_id: &str,
        body: &str,
    ) -> Reply {
        let mut router = http::mount(Arc::clone(&self.state));
        if let Some(context) = caller {
            router = router.layer(Extension(context));
        }
        let request = Request::builder()
            .method("PATCH")
            .uri(format!("/v2/organization/{organization_id}"))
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
    fn detail(&self) -> String {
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

    pub(crate) fn detail_error(&self) -> String {
        self.detail()
    }

    // 422 body-decode refusals: {"detail": "..."}
    pub(crate) fn validation_detail(&self) -> String {
        self.detail()
    }
}

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn assert_number(value: &JsonData, expected: f64) {
    let JsonData::Number(number) = value else {
        panic!("the value is not a number: {value:?}");
    };
    assert_eq!(number.as_f64().unwrap().to_bits(), expected.to_bits());
}

pub(crate) fn assert_refused(reply: &Reply, status: u16, message: &str) {
    assert_eq!(reply.status, StatusCode::from_u16(status).unwrap());
    assert_eq!(reply.detail_error(), message);
}

pub(crate) const ACTOR_MISSING: &str =
    "Cannot associate a user_id to this action. Check `/key/info` to validate if 'user_id' is set.";
