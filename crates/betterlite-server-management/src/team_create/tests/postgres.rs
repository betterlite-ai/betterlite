#![allow(
    clippy::too_many_lines,
    reason = "each named case states one pinned row or failure effect and asserts it end to end"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::member_row_write::Settings as MemberSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_create::Settings as LegacyDefaults;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_config::sections::team_limits::Settings as TeamLimitSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_secrets::secret_codec::CALLBACK_VAR_ENCRYPTED_PREFIX;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::types::{FromSql, ToSql};
use tokio_postgres::{Config, NoTls};

use crate::member_row_write::fixtures::budgets::FakeBudget;
use crate::team_callbacks::cipher::CallbackVarsCipher;
use crate::team_fields::validation::TeamMetadataValidatorRegistry;
use crate::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use crate::team_parent_limits::request::TeamLimitRequest;
use crate::team_request_contracts::create::NewTeamRequest;

use super::super::audit::SinkTeamCreateAudit;
use super::super::error::TeamCreateError;
use super::super::ports::{InsertedTeam, TeamCreateAudit, TeamCreateBackend};
use super::super::postgres::PostgresTeamCreate;
use super::super::service::{TeamCreateCall, TeamCreatePorts, TeamCreateSettings};
use super::support::{
    FakeAudit, FakeBudgetWrites, FixedIds, RecordingCache, admin, cipher, failing_cipher, lookup,
    principal, request,
};

const FAILURES: &str = r#"CREATE TABLE IF NOT EXISTS test_failures ("stage" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_fail_team_insert() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'team') THEN
        RAISE EXCEPTION 'injected failure at team insert';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_team_insert BEFORE INSERT ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_fail_team_insert();
CREATE OR REPLACE FUNCTION test_fail_group_update() RETURNS TRIGGER AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM test_failures WHERE "stage" = 'access_group') THEN
        RAISE EXCEPTION 'injected failure at access group reconcile';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_fail_group_update BEFORE UPDATE ON "LiteLLM_AccessGroupTable" FOR EACH ROW EXECUTE FUNCTION test_fail_group_update();
CREATE TABLE IF NOT EXISTS test_team_insert_snapshot ("team_id" TEXT NOT NULL, "members_with_roles" TEXT NOT NULL);
CREATE OR REPLACE FUNCTION test_capture_team_insert() RETURNS TRIGGER AS $$
BEGIN
    INSERT INTO test_team_insert_snapshot ("team_id", "members_with_roles") VALUES (NEW."team_id", NEW."members_with_roles"::text);
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER test_capture_team_insert AFTER INSERT ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION test_capture_team_insert();"#;

const INSERT_FAILURE: &str = r#"INSERT INTO test_failures ("stage") VALUES ($1)"#;
pub(super) const INSERT_ACCESS_GROUP: &str = r#"INSERT INTO "LiteLLM_AccessGroupTable" ("access_group_id", "access_group_name", "assigned_team_ids") VALUES ($1, $2, ARRAY[$3]::TEXT[])"#;
pub(super) const SELECT_ACCESS_GROUP: &str =
    r#"SELECT "assigned_team_ids" FROM "LiteLLM_AccessGroupTable" WHERE "access_group_id" = $1"#;
const SELECT_TEAM_JSON: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_TeamTable" t WHERE t."team_id" = $1"#;
const SELECT_ALIASES: &str = r#"SELECT "aliases"::text FROM "LiteLLM_ModelTable" WHERE "id" = $1"#;
const SELECT_ALIAS_CREATED: &str =
    r#"SELECT "created_by" FROM "LiteLLM_ModelTable" WHERE "id" = $1"#;
const SELECT_ALIAS_UPDATED: &str =
    r#"SELECT "updated_by" FROM "LiteLLM_ModelTable" WHERE "id" = $1"#;
const SELECT_MODEL_ID: &str = r#"SELECT "model_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_PERMISSION: &str = r#"SELECT "mcp_servers"::text FROM "LiteLLM_ObjectPermissionTable" WHERE "object_permission_id" = $1"#;
const SELECT_ROUTER: &str =
    r#"SELECT "router_settings"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_METADATA: &str =
    r#"SELECT "metadata"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_RESET_AT: &str =
    r#"SELECT "budget_reset_at"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_LIMITS: &str =
    r#"SELECT "budget_limits"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const SELECT_SNAPSHOT: &str =
    r#"SELECT "members_with_roles" FROM test_team_insert_snapshot WHERE "team_id" = $1"#;
const SELECT_ROSTER: &str =
    r#"SELECT "members_with_roles"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
pub(super) const COUNT_ALIASES: &str = r#"SELECT count(*) FROM "LiteLLM_ModelTable""#;
pub(super) const COUNT_PERMISSIONS: &str =
    r#"SELECT count(*) FROM "LiteLLM_ObjectPermissionTable""#;
const COUNT_AUDIT: &str = r#"SELECT count(*) FROM "LiteLLM_AuditLogTable""#;

pub(super) const NO_PARAMETERS: &[&(dyn ToSql + Sync)] = &[];

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Database {
    fixture: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
    availability: Availability,
    member_settings: MemberSettings,
}

impl Database {
    async fn open() -> Self {
        let url = Environment::parse_from(["team-create-tests"])
            .url
            .map(SecretString::from);
        let mut statements = pinned_schema::statements()
            .await
            .expect("the pinned schema statements");
        statements.push(FAILURES.to_owned());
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
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            fixture,
            pool,
            store,
            availability: Availability::default(),
            member_settings: MemberSettings {
                max_internal_user_budget: None,
                internal_user_budget_duration: None,
            },
        }
    }

    async fn client(&self) -> deadpool_postgres::Client {
        self.pool.get().await.expect("a pooled connection")
    }

    pub(super) async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let client = self.client().await;
        client.execute(sql, params).await.expect("the statement");
    }

    async fn optional<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Option<T>
    where
        T: for<'row> FromSql<'row>,
    {
        let client = self.client().await;
        client
            .query_opt(sql, params)
            .await
            .expect("the row")
            .map(|row| row.get(0))
    }

    pub(super) async fn one<T>(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> T
    where
        T: for<'row> FromSql<'row>,
    {
        self.optional(sql, params).await.expect("a row")
    }

    pub(super) async fn team_text(&self, team_id: &str) -> Option<String> {
        self.optional(SELECT_TEAM_JSON, &[&team_id]).await
    }

    async fn metadata(&self, team_id: &str) -> BTreeMap<String, JsonData> {
        let stored: Option<String> = self.optional(SELECT_METADATA, &[&team_id]).await;
        let decoded = decoded_json(stored.expect("a metadata column"));
        let JsonData::Object(fields) = decoded else {
            panic!("the metadata column is an object");
        };
        fields
    }

    pub(super) async fn fail_at(&self, stage: &str) {
        self.exec(INSERT_FAILURE, &[&stage]).await;
    }

    async fn close(self) {
        self.pool.close();
        // the closed pool's driver needs a turn to close its socket before DROP DATABASE
        yield_now().await;
        self.fixture
            .close_async()
            .await
            .expect("the database drops");
    }
}

fn decoded_json(stored: String) -> JsonData {
    let parsed: JsonData = serde_json::from_str(&stored).expect("valid JSON");
    if let JsonData::String(inner) = parsed {
        serde_json::from_str(&inner).expect("the JSON string holds JSON")
    } else {
        parsed
    }
}

pub(super) struct Fakes {
    budget: FakeBudget,
    audit: Arc<dyn TeamCreateAudit>,
    writes: FakeBudgetWrites,
}

impl Fakes {
    pub(super) fn new() -> Self {
        Self {
            budget: FakeBudget::resolving(None),
            audit: Arc::new(FakeAudit::default()),
            writes: FakeBudgetWrites::created("member-budget-id"),
        }
    }

    pub(super) fn with_budget(mut self, budget: FakeBudget) -> Self {
        self.budget = budget;
        self
    }

    fn with_audit(mut self, audit: Arc<dyn TeamCreateAudit>) -> Self {
        self.audit = audit;
        self
    }

    pub(super) fn with_writes(mut self, writes: FakeBudgetWrites) -> Self {
        self.writes = writes;
        self
    }
}

struct Case<'a> {
    request: &'a NewTeamRequest,
    caller: &'a UserAPIKeyAuth,
    cipher: &'a dyn CallbackVarsCipher,
    fakes: &'a Fakes,
}

pub(super) fn case<'a>(
    request: &'a NewTeamRequest,
    caller: &'a UserAPIKeyAuth,
    cipher: &'a dyn CallbackVarsCipher,
    fakes: &'a Fakes,
) -> Case<'a> {
    Case {
        request,
        caller,
        cipher,
        fakes,
    }
}

pub(super) struct Fixture {
    pub(super) database: Database,
    cache: Arc<RecordingCache>,
    team_limits: TeamLimitSettings,
    legacy: LegacyDefaults,
    budget_reset: BudgetResetSettings,
    zones: TimeZoneDatabase,
    now: DateTime<Utc>,
}

impl Fixture {
    pub(super) async fn open() -> Self {
        Self {
            database: Database::open().await,
            cache: Arc::new(RecordingCache::with_user(None)),
            team_limits: TeamLimitSettings::default(),
            legacy: LegacyDefaults::default(),
            budget_reset: BudgetResetSettings::default(),
            zones: TimeZoneDatabase::from_env(),
            now: "2026-01-02T03:04:05Z".parse().expect("a fixed instant"),
        }
    }

    pub(super) fn backend(&self, fakes: &Fakes) -> PostgresTeamCreate<'_> {
        PostgresTeamCreate {
            store: &self.database.store,
            cache: None,
            member_settings: &self.database.member_settings,
            member_params: None,
            member_budget: &fakes.budget,
            availability: &self.database.availability,
            timeout: MEMBER_ADD_TX_TIMEOUT,
        }
    }

    pub(super) async fn run_case(
        &self,
        case: &Case<'_>,
    ) -> Result<LiteLLMTeamTable, TeamCreateError> {
        let backend = self.backend(case.fakes);
        self.run_backend(&backend, case).await
    }

    pub(super) async fn run_backend(
        &self,
        backend: &dyn TeamCreateBackend,
        case: &Case<'_>,
    ) -> Result<LiteLLMTeamTable, TeamCreateError> {
        let users = lookup(&self.cache);
        let ports = TeamCreatePorts {
            backend,
            budget_writes: &case.fakes.writes,
            budget_ids: &FixedIds,
            users: &users,
            cipher: case.cipher,
            audit: case.fakes.audit.as_ref(),
        };
        let settings = TeamCreateSettings {
            team_limits: &self.team_limits,
            legacy_defaults: &self.legacy,
            budget_reset: &self.budget_reset,
            clocks: ResetClocks {
                reset_now: self.now,
                calendar_now: self.now,
                calendar_timezone: None,
            },
            timezone_database: &self.zones,
            models: None,
            configured: None,
            metadata_validators: &TeamMetadataValidatorRegistry::default(),
            metadata_settings: &TeamFieldsSettings::default(),
            proxy_admin_name: "litellm_proxy_admin",
            now: self.now,
        };
        super::super::service::create_team(
            &ports,
            &settings,
            TeamCreateCall {
                request: case.request,
                caller: case.caller,
                principal: &principal(true),
                litellm_changed_by: None,
            },
        )
        .await
    }

    pub(super) async fn close(self) {
        self.database.close().await;
    }
}

pub(super) struct FailingCacheBackend<'a>(pub(super) PostgresTeamCreate<'a>);

#[async_trait]
impl TeamCreateBackend for FailingCacheBackend<'_> {
    fn has_database(&self) -> bool {
        self.0.has_database()
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, TeamCreateError> {
        self.0.team_exists(team_id).await
    }

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, TeamCreateError> {
        self.0.organization(organization_id).await
    }

    async fn check_org_limits(
        &self,
        organization: &OrganizationTable,
        request: &TeamLimitRequest<'_>,
    ) -> Result<(), TeamCreateError> {
        self.0.check_org_limits(organization, request).await
    }

    async fn create_model_alias(
        &self,
        aliases: &BTreeMap<String, JsonData>,
        actor: &str,
    ) -> Result<i64, TeamCreateError> {
        self.0.create_model_alias(aliases, actor).await
    }

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamCreateError> {
        self.0.set_object_permission(fields, is_proxy_admin).await
    }

    async fn insert_team(
        &self,
        fields: BTreeMap<String, JsonData>,
    ) -> Result<InsertedTeam, TeamCreateError> {
        self.0.insert_team(fields).await
    }

    async fn invalidate_access_groups(&self, _groups: &[String]) -> Result<(), TeamCreateError> {
        Err(TeamCreateError::Failure(String::from(
            "injected cache eviction failure",
        )))
    }

    async fn add_members(
        &self,
        team: &mut LiteLLMTeamTable,
        roster: &[Member],
        caller: &UserAPIKeyAuth,
        proxy_admin_name: &str,
    ) -> Result<(), TeamCreateError> {
        self.0
            .add_members(team, roster, caller, proxy_admin_name)
            .await
    }
}

// the task's postgres-tests check selects team_create::tests::postgres_pinned_rows, so the wrapper lives in tests.rs
pub(super) async fn pinned_rows() {
    alias_actor_and_json().await;
    object_permission().await;
    member_budget().await;
    premium_and_ordinary_metadata().await;
    budget_reset_and_windows().await;
    null_router_settings_empty_object().await;
    encrypted_callback_slots().await;
    callback_prefix_idempotence().await;
    callback_encryption_failure_passthrough().await;
    team_access_groups_same_transaction().await;
    empty_roster_then_members().await;
    audit_snapshot_and_actor().await;
    audit_snapshot_double_encoded().await;
    audit_disabled_skips_event().await;
    mit_audit_enabled_still_no_storage().await;
    text_array_columns_keep_their_values().await;
    supplied_router_settings_are_stored().await;
    second_alias_gets_its_own_row().await;
    existing_team_id_is_refused().await;
    organization_ceiling_is_enforced().await;
    all_proxy_grant_is_admin_only().await;
}

async fn alias_actor_and_json() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"alias-team","model_aliases":{"gpt-4":"deployment-a"}}"#);
    let caller = super::support::caller(r#"{"user_id":"creator","user_role":"proxy_admin"}"#);
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let model_id: Option<i64> = fixture
        .database
        .optional(SELECT_MODEL_ID, &[&"alias-team"])
        .await;
    let model_id = model_id.expect("the model id points at the alias row");
    let id = i32::try_from(model_id).expect("the alias row id");
    let aliases: String = fixture.database.one(SELECT_ALIASES, &[&id]).await;
    let created_by: String = fixture.database.one(SELECT_ALIAS_CREATED, &[&id]).await;
    let updated_by: String = fixture.database.one(SELECT_ALIAS_UPDATED, &[&id]).await;
    assert!(aliases.contains("deployment-a"), "{aliases}");
    assert_eq!(created_by, "creator");
    assert_eq!(updated_by, "creator");
    fixture.close().await;
}

async fn object_permission() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"permission-team","object_permission":{"mcp_servers":["srv-a"],"models":["gpt-4"]}}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored = fixture
        .database
        .one::<String>(SELECT_TEAM_JSON, &[&"permission-team"])
        .await;
    let JsonData::Object(fields) = decoded_json(stored) else {
        panic!("the team row is an object");
    };
    let Some(JsonData::String(permission_id)) = fields.get("object_permission_id") else {
        panic!("the team row points at its permission row");
    };
    let servers: String = fixture
        .database
        .one(SELECT_PERMISSION, &[&permission_id])
        .await;
    assert_eq!(servers, r#"["srv-a"]"#);
    fixture.close().await;
}

async fn member_budget() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"budget-team","team_member_budget":10}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let metadata = fixture.database.metadata("budget-team").await;
    assert_eq!(
        metadata.get("team_member_budget_id"),
        Some(&JsonData::String(String::from("member-budget-id")))
    );
    let requests = fakes.writes.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].max_budget, Some(Amount(Decimal::from(10_i32))));
    fixture.close().await;
}

async fn premium_and_ordinary_metadata() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"metadata-team","tags":["team-tag"],"model_rpm_limit":{"gpt-4":5},"policies":["policy-a"]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let metadata = fixture.database.metadata("metadata-team").await;
    assert_eq!(
        metadata.get("tags"),
        Some(&JsonData::Array(vec![JsonData::String(String::from(
            "team-tag"
        ))]))
    );
    assert!(metadata.contains_key("model_rpm_limit"), "{metadata:?}");
    assert!(metadata.contains_key("policies"), "{metadata:?}");
    let stored: String = fixture
        .database
        .one(SELECT_TEAM_JSON, &[&"metadata-team"])
        .await;
    let JsonData::Object(fields) = decoded_json(stored) else {
        panic!("the team row is an object");
    };
    assert!(fields.contains_key("policies"), "the policies column stays");
    fixture.close().await;
}

async fn budget_reset_and_windows() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"reset-team","budget_duration":"1d","budget_limits":[{"budget_duration":"1d","max_budget":10}]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let reset_at: Option<String> = fixture
        .database
        .optional(SELECT_RESET_AT, &[&"reset-team"])
        .await;
    assert!(reset_at.is_some(), "budget_reset_at is set");
    let limits: Option<String> = fixture
        .database
        .optional(SELECT_LIMITS, &[&"reset-team"])
        .await;
    let limits = limits.expect("budget_limits is stored");
    assert!(limits.contains("reset_at"), "{limits}");
    assert!(
        limits.contains('T'),
        "the window reset_at is an ISO timestamp: {limits}"
    );
    fixture.close().await;
}

async fn null_router_settings_empty_object() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"router-team","router_settings":null}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored: Option<String> = fixture
        .database
        .optional(SELECT_ROUTER, &[&"router-team"])
        .await;
    let decoded = decoded_json(stored.expect("a router_settings column"));
    assert_eq!(decoded, JsonData::Object(BTreeMap::new()));
    fixture.close().await;
}

fn callback_metadata() -> NewTeamRequest {
    request(
        r#"{"team_id":"callback-team","metadata":{"logging":[{"callback_name":"slack","callback_type":"success","callback_vars":{"api_key":"plain-secret","region":"us-east-1"}}],"callback_settings":{"callback_vars":{"api_key":"plain-secret"},"callback_type":"success","callback_name":"slack"},"owner":"ops"}}"#,
    )
}

async fn encrypted_callback_slots() {
    let fixture = Fixture::open().await;
    let team = callback_metadata();
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let metadata = fixture.database.metadata("callback-team").await;
    let stored = serde_json::to_string(&JsonData::Object(metadata)).expect("the stored metadata");
    assert!(
        stored.contains(CALLBACK_VAR_ENCRYPTED_PREFIX),
        "both callback slots are encrypted: {stored}"
    );
    assert!(!stored.contains("plain-secret"), "{stored}");
    assert!(
        stored.contains("us-east-1"),
        "the nonsensitive value stays: {stored}"
    );
    fixture.close().await;
}

async fn callback_prefix_idempotence() {
    let fixture = Fixture::open().await;
    let sealed = format!("{CALLBACK_VAR_ENCRYPTED_PREFIX}already-sealed");
    let body = format!(
        r#"{{"team_id":"prefix-team","metadata":{{"logging":[{{"callback_vars":{{"api_key":"{sealed}"}}}}]}}}}"#
    );
    let team = request(&body);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let metadata = fixture.database.metadata("prefix-team").await;
    let stored = serde_json::to_string(&JsonData::Object(metadata)).expect("the stored metadata");
    assert!(stored.contains(&sealed), "{stored}");
    assert!(!stored.contains("litellm_enc::litellm_enc::"), "{stored}");
    fixture.close().await;
}

async fn callback_encryption_failure_passthrough() {
    let fixture = Fixture::open().await;
    let team = callback_metadata();
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = failing_cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create still succeeds");
    let metadata = fixture.database.metadata("callback-team").await;
    let stored = serde_json::to_string(&JsonData::Object(metadata)).expect("the stored metadata");
    assert!(
        stored.contains("plain-secret"),
        "the plaintext fallback stays: {stored}"
    );
    fixture.close().await;
}

async fn team_access_groups_same_transaction() {
    let fixture = Fixture::open().await;
    fixture
        .database
        .exec(INSERT_ACCESS_GROUP, &[&"ag-1", &"group-one", &"group-team"])
        .await;
    let team = request(r#"{"team_id":"group-team"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let groups: Vec<String> = fixture.database.one(SELECT_ACCESS_GROUP, &[&"ag-1"]).await;
    assert!(
        groups.is_empty(),
        "the reconcile detached the team in the same commit"
    );
    assert!(fixture.database.team_text("group-team").await.is_some());
    fixture.close().await;
}

async fn empty_roster_then_members() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"roster-team","members_with_roles":[{"user_id":"u1","role":"user"}]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let snapshot: String = fixture
        .database
        .one(SELECT_SNAPSHOT, &[&"roster-team"])
        .await;
    assert_eq!(decoded_json(snapshot), JsonData::Array(Vec::new()));
    let roster: String = fixture.database.one(SELECT_ROSTER, &[&"roster-team"]).await;
    let JsonData::Array(members) = decoded_json(roster) else {
        panic!("the roster is an array");
    };
    assert_eq!(members.len(), 1);
    fixture.close().await;
}

async fn audit_snapshot_and_actor() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"audit-team","members_with_roles":[{"user_id":"u1","role":"user"}],"metadata":{"owner":"ops"}}"#,
    );
    let caller = super::support::caller(r#"{"user_id":"creator","user_role":"proxy_admin"}"#);
    let audit = Arc::new(FakeAudit::enabled());
    let fakes = Fakes::new().with_audit(audit.clone());
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let entry = audit.only_entry();
    assert_eq!(entry.object_id, "audit-team");
    assert_eq!(entry.caller.user_id.as_deref(), Some("creator"));
    let JsonData::Object(fields) = decoded_json(entry.after_value.clone()) else {
        panic!("the snapshot is an object");
    };
    let Some(JsonData::Object(metadata)) = fields.get("metadata") else {
        panic!("the snapshot metadata is plaintext");
    };
    assert_eq!(
        metadata.get("owner"),
        Some(&JsonData::String(String::from("ops")))
    );
    let Some(JsonData::Array(members)) = fields.get("members_with_roles") else {
        panic!("the snapshot carries the final roster");
    };
    assert_eq!(members.len(), 1);
    fixture.close().await;
}

async fn audit_snapshot_double_encoded() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"double-team","metadata":{"owner":"ops"}}"#);
    let caller = admin();
    let audit = Arc::new(FakeAudit::enabled());
    let fakes = Fakes::new().with_audit(audit.clone());
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let entry = audit.only_entry();
    let outer: JsonData = serde_json::from_str(&entry.after_value).expect("a JSON string");
    let JsonData::String(inner) = outer else {
        panic!("updated_values is json.dumps of a JSON string");
    };
    let JsonData::Object(fields) = decoded_json(inner) else {
        panic!("the inner JSON is the snapshot object");
    };
    assert!(fields.contains_key("metadata"));
    fixture.close().await;
}

async fn audit_disabled_skips_event() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"quiet-team"}"#);
    let caller = admin();
    let audit = Arc::new(FakeAudit::default());
    let fakes = Fakes::new().with_audit(audit.clone());
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    assert!(audit.entries.lock().unwrap().is_empty());
    fixture.close().await;
}

async fn mit_audit_enabled_still_no_storage() {
    let fixture = Fixture::open().await;
    let repository = Arc::new(UnavailableRepository);
    let sink = Arc::new(AuditEventSink {
        settings: Arc::new(ConfiguredAuditSettings {
            config: audit_config(),
            callbacks: Vec::new(),
        }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::new(DroppingSpawner),
        )),
        repository: Arc::<UnavailableRepository>::clone(&repository),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| String::from("audit-id")),
    });
    let audit = Arc::new(SinkTeamCreateAudit {
        sink,
        spawner: Arc::new(DroppingSpawner),
    });
    let fakes = Fakes::new().with_audit(audit);
    let team = request(r#"{"team_id":"mit-audit-team"}"#);
    let caller = admin();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create succeeds");
    let rows: i64 = fixture.database.one(COUNT_AUDIT, NO_PARAMETERS).await;
    assert_eq!(rows, 0, "the MIT audit path stores no row");
    fixture.close().await;
}

async fn text_array_columns_keep_their_values() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"array-team","admins":["alpha"],"members":["member-a"],"models":["gpt-4"],"policies":["policy-a"]}"#,
    );
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored: String = fixture
        .database
        .one(SELECT_TEAM_JSON, &[&"array-team"])
        .await;
    let JsonData::Object(fields) = decoded_json(stored) else {
        panic!("the team row is an object");
    };
    for (name, value) in [
        ("admins", "alpha"),
        ("members", "member-a"),
        ("models", "gpt-4"),
        ("policies", "policy-a"),
    ] {
        assert_eq!(
            fields.get(name),
            Some(&JsonData::Array(vec![JsonData::String(String::from(
                value
            ))])),
            "{name}: {fields:?}"
        );
    }
    fixture.close().await;
}

async fn supplied_router_settings_are_stored() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"router-set-team","router_settings":{"num_retries":2}}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the create");
    let stored: Option<String> = fixture
        .database
        .optional(SELECT_ROUTER, &[&"router-set-team"])
        .await;
    let JsonData::Object(settings) = decoded_json(stored.expect("a router_settings column")) else {
        panic!("router_settings is an object");
    };
    assert_eq!(
        settings.get("num_retries"),
        Some(&JsonData::Number(serde_json::Number::from(2_i64))),
        "{settings:?}"
    );
    fixture.close().await;
}

async fn second_alias_gets_its_own_row() {
    let fixture = Fixture::open().await;
    let first =
        request(r#"{"team_id":"first-alias-team","model_aliases":{"gpt-4":"deployment-a"}}"#);
    let second =
        request(r#"{"team_id":"second-alias-team","model_aliases":{"gpt-4":"deployment-b"}}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&first, &caller, &crypto, &fakes))
        .await
        .expect("the first create");
    fixture
        .run_case(&case(&second, &caller, &crypto, &fakes))
        .await
        .expect("the second create");
    let model_id: Option<i64> = fixture
        .database
        .optional(SELECT_MODEL_ID, &[&"second-alias-team"])
        .await;
    let model_id = model_id.expect("the second team points at its alias row");
    let id = i32::try_from(model_id).expect("the alias row id");
    let aliases: String = fixture.database.one(SELECT_ALIASES, &[&id]).await;
    assert!(aliases.contains("deployment-b"), "{aliases}");
    assert!(!aliases.contains("deployment-a"), "{aliases}");
    fixture.close().await;
}

async fn existing_team_id_is_refused() {
    let fixture = Fixture::open().await;
    let team = request(r#"{"team_id":"taken-team"}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .expect("the first create");
    let error = fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 400);
    assert!(
        message.contains("Team id = taken-team already exists"),
        "{message}"
    );
    fixture.close().await;
}

async fn organization_ceiling_is_enforced() {
    let fixture = Fixture::open().await;
    fixture
        .database
        .exec(
            r#"INSERT INTO "LiteLLM_BudgetTable" ("budget_id","max_budget","created_by","updated_by") VALUES ('org-budget',100,'seed','seed')"#,
            NO_PARAMETERS,
        )
        .await;
    fixture
        .database
        .exec(
            r#"INSERT INTO "LiteLLM_OrganizationTable" ("organization_id","organization_alias","budget_id","models","created_by","updated_by") VALUES ('org-1','org-one','org-budget',ARRAY[]::TEXT[],'seed','seed')"#,
            NO_PARAMETERS,
        )
        .await;
    let team = request(r#"{"team_id":"org-team","organization_id":"org-1","max_budget":200}"#);
    let caller = admin();
    let fakes = Fakes::new();
    let crypto = cipher();
    let error = fixture
        .run_case(&case(&team, &caller, &crypto, &fakes))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 400);
    assert!(message.contains("max_budget"), "{message}");
    fixture.close().await;
}

async fn all_proxy_grant_is_admin_only() {
    let fixture = Fixture::open().await;
    let team = request(
        r#"{"team_id":"grant-team","object_permission":{"mcp_servers":["all-proxy-mcpservers"]}}"#,
    );
    let fakes = Fakes::new();
    let crypto = cipher();
    let error = fixture
        .run_case(&case(
            &team,
            &super::support::ordinary("creator"),
            &crypto,
            &fakes,
        ))
        .await
        .unwrap_err();
    let (status, message) = match &error {
        TeamCreateError::Http { status, message } => (*status, message.clone()),
        TeamCreateError::NoDatabase | TeamCreateError::Failure(_) => {
            panic!("expected an HTTPException, got {error:?}")
        }
    };
    assert_eq!(status, 403);
    assert!(message.contains("Only a proxy admin"), "{message}");
    let allowed = request(
        r#"{"team_id":"grant-team-admin","object_permission":{"mcp_servers":["all-proxy-mcpservers"]}}"#,
    );
    fixture
        .run_case(&case(&allowed, &admin(), &crypto, &fakes))
        .await
        .expect("a proxy admin may grant the sentinel");
    fixture.close().await;
}

fn audit_config() -> AuditConfig {
    AuditConfig {
        store_audit_logs: Some(true),
        store_audit_logs_env: None,
        audit_log_callbacks: Vec::new(),
        s3_audit_callback_params: None,
    }
}

#[derive(Default)]
struct UnavailableRepository;

#[async_trait]
impl AuditLogRepository for UnavailableRepository {
    fn available(&self) -> bool {
        false
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Err(AuditRepositoryError::Unavailable)
    }
}

struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

struct DroppingSpawner;

impl AuditTaskSpawner for DroppingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        drop(task);
    }
}
