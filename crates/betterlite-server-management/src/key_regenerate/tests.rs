#![cfg(test)]

pub(crate) mod db_effects;
pub(crate) mod doubles;
mod fixtures;
mod group_checks;
pub(crate) mod log_capture;
mod logging;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_rotation_write::Settings as KeyRotationSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret, SecretString};
use tokio_util::task::TaskTracker;

use super::flow::regenerate_key;
use super::ports::{
    DatabaseDeps, EarlyDeps, GrantContext, KeyRowError, KeyRows, MasterKeyRotation, ResourceGrants,
};
use crate::key_create_caller::CreateCaller;
use crate::key_info::access_support::{empty_team_lookup, team_lookup};
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_regenerate::tests::db_effects::{DbEffects, Failure};
use crate::key_regenerate::tests::doubles::{
    FixedRandom, Recorder, TestDatabase, TestPolicy, existing_row, old_hash,
};
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::service::{RotationSettings, RotationTime};

fn instant() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-05-06T07:08:09Z")
        .expect("the fixed instant parses")
        .with_timezone(&Utc)
}

fn principal(admin: bool) -> Principal {
    let text = if admin {
        r#"{"principal_type":"human","subject":"admin","roles":["platform_admin"],"auth_method":"api_key"}"#
    } else {
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#
    };
    serde_json::from_str(text).expect("a principal")
}

fn caller(user_id: &str, role: Option<UserRole>) -> CreateCaller {
    CreateCaller {
        user_id: Some(user_id.to_owned()),
        user_role: role,
        team_id: None,
        is_session_token: false,
        max_budget: None,
        user_max_budget: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

fn body(fields: &[(&str, JsonData)]) -> RegenerateKeyRequest {
    let mut object = BTreeMap::new();
    for (name, value) in fields {
        object.insert((*name).to_owned(), value.clone());
    }
    RegenerateKeyRequest::read(&TypedValue {
        json: JsonData::Object(object),
    })
    .expect("the regenerate body decodes")
}

fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

fn key(key: &str) -> (&'static str, JsonData) {
    ("key", text(key))
}

fn row(user_id: Option<&str>, team_id: Option<&str>) -> LiteLLMVerificationToken {
    let mut stored = existing_row();
    stored.user_id = user_id.map(str::to_owned);
    stored.team_id = team_id.map(str::to_owned);
    stored.access_group_ids = None;
    stored.metadata = Payload::default();
    stored
}

#[derive(Default)]
struct RecorderState {
    lookups: Vec<String>,
    reads: usize,
    master_calls: usize,
    grants: Vec<&'static str>,
    search_saw_normalized: bool,
}

impl RecorderState {
    fn note_lookup(&mut self, hashed: &str) {
        self.lookups.push(hashed.to_owned());
        self.reads = self.reads.saturating_add(1);
    }
}

// whether the fake row read answers or surfaces a database failure
enum RowLookup {
    Answers,
    Fails,
}

struct World {
    row: Option<LiteLLMVerificationToken>,
    lookup: RowLookup,
    master_key: Option<String>,
    has_database: bool,
    changed_by: Option<String>,
    master_error: Option<CaughtFailure>,
    normalize_mcp: bool,
    recorder: Recorder,
    teams: TeamLookup,
    config: KeyRotationSettings,
    reset: BudgetResetSettings,
    tz: TimeZoneDatabase,
    now: DateTime<Utc>,
    principal: Principal,
    policy: TestPolicy,
    randomness: FixedRandom,
    state: Mutex<RecorderState>,
}

impl World {
    fn new(row: Option<LiteLLMVerificationToken>) -> Self {
        Self {
            row,
            lookup: RowLookup::Answers,
            master_key: None,
            has_database: true,
            changed_by: None,
            master_error: None,
            normalize_mcp: false,
            recorder: Recorder::default(),
            teams: empty_team_lookup(),
            config: KeyRotationSettings::default(),
            reset: BudgetResetSettings::default(),
            tz: TimeZoneDatabase::from_env(),
            now: instant(),
            principal: principal(false),
            policy: TestPolicy,
            randomness: FixedRandom { byte: 7 },
            state: Mutex::new(RecorderState::default()),
        }
    }

    fn with_teams(mut self, teams: TeamLookup) -> Self {
        self.teams = teams;
        self
    }

    fn state(&self) -> MutexGuard<'_, RecorderState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn run(
        &self,
        caller: &CreateCaller,
        data: Option<&mut RegenerateKeyRequest>,
        path: Option<&str>,
    ) -> Result<GenerateKeyResponse, CaughtFailure> {
        let early = EarlyDeps {
            caller,
            principal: &self.principal,
            master: self,
            master_key: self.master_key.as_deref(),
            has_database: self.has_database,
        };
        let settings = RotationSettings {
            config: &self.config,
            upperbounds: None,
            policy: &self.policy,
            randomness: &self.randomness,
        };
        let time = RotationTime {
            now: self.now,
            reset: &self.reset,
            timezone: None,
            database: &self.tz,
        };
        let database = DatabaseDeps {
            rows: self,
            teams: &self.teams,
            grants: self,
            effects: &self.recorder,
            settings: &settings,
            time: &time,
            changed_by: self.changed_by.as_deref(),
        };
        regenerate_key(&early, Some(&database), path, data).await
    }
}

#[async_trait]
impl KeyRows for World {
    async fn find(&self, hashed: &str) -> Result<Option<LiteLLMVerificationToken>, KeyRowError> {
        self.state().note_lookup(hashed);
        if matches!(self.lookup, RowLookup::Fails) {
            return Err(KeyRowError::Read(DbError::<Infallible>::NoDbConnected));
        }
        Ok(self.row.clone())
    }
}

#[async_trait]
impl MasterKeyRotation for World {
    async fn rotate(
        &self,
        _caller: &CreateCaller,
        _new_master_key: &SecretString,
    ) -> Result<(), CaughtFailure> {
        self.state().master_calls += 1;
        self.master_error
            .as_ref()
            .map_or(Ok(()), |error| Err(error.clone()))
    }
}

#[async_trait]
impl ResourceGrants for World {
    async fn mcp_servers(
        &self,
        permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        self.state().grants.push("mcp");
        if !self.normalize_mcp {
            return Ok(());
        }
        if let Some(JsonData::Object(fields)) = permission {
            fields.insert(
                String::from("mcp_servers"),
                JsonData::Array(vec![text("srv-1")]),
            );
        }
        Ok(())
    }

    async fn search_tools(&self, grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        let saw = matches!(
            grants.permission,
            Some(JsonData::Object(fields)) if fields.contains_key("mcp_servers")
        );
        self.state().grants.push("search");
        self.state().search_saw_normalized = saw;
        Ok(())
    }

    async fn vector_stores(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        self.state().grants.push("vector");
        Ok(())
    }
}

fn http(failure: &CaughtFailure) -> (u16, String) {
    match failure {
        CaughtFailure::Http { status, detail } => (*status, detail.text().to_owned()),
        other @ (CaughtFailure::Proxy(_) | CaughtFailure::Failure { .. }) => {
            panic!("expected an HTTP failure, got {other:?}")
        }
    }
}

#[tokio::test]
async fn native_virtual_regeneration_without_license() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let response = world
        .run(&caller("user-1", None), None, Some(&old_hash()))
        .await
        .expect("a licensed-free regeneration succeeds");
    let secret = response
        .response
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .expect("the response carries the new key");
    assert!(secret.expose_secret().starts_with("sk-"));
    assert!(world.recorder.names().contains(&"update_token"));
}

#[tokio::test]
async fn body_target_precedence() {
    let world = World::new(None);
    let mut data = body(&[key("body-hash")]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), Some("path-hash"))
        .await
        .err()
        .expect("no row answers");
    assert_eq!(http(&error).0, 404);
    assert_eq!(world.state().lookups, ["body-hash"]);
}

#[tokio::test]
async fn empty_target_400() {
    let world = World::new(None);
    let error = world
        .run(&caller("user-1", None), None, Some(""))
        .await
        .err()
        .expect("an empty target is refused");
    assert_eq!(http(&error), (400, String::from("No key passed in.")));
}

#[tokio::test]
async fn missing_db_500() {
    let mut world = World::new(None);
    world.has_database = false;
    let error = world
        .run(&caller("user-1", None), None, Some("hash"))
        .await
        .err()
        .expect("a proxy without a database refuses");
    assert_eq!(
        http(&error),
        (500, String::from("DB not connected. prisma_client is None"))
    );
}

// the missing database answers before the master branch, so a master target still gets the 500 and no rotation
#[tokio::test]
async fn missing_db_before_master_branch() {
    let mut world = World::new(None);
    world.has_database = false;
    world.master_key = Some(String::from("sk-master"));
    let mut data = body(&[key("sk-master"), ("new_master_key", text("sk-new-master"))]);
    let error = world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            None,
        )
        .await
        .err()
        .expect("a proxy without a database refuses before rotating the master key");
    assert_eq!(
        http(&error),
        (500, String::from("DB not connected. prisma_client is None"))
    );
    assert_eq!(world.state().master_calls, 0);
}

#[tokio::test]
async fn missing_master_replacement_400() {
    let mut world = World::new(None);
    world.master_key = Some(String::from("sk-master"));
    let mut data = body(&[key("sk-master")]);
    let error = world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            None,
        )
        .await
        .err()
        .expect("the master branch needs the replacement");
    assert_eq!(
        http(&error),
        (400, String::from("New master key is required."))
    );
    assert_eq!(world.state().master_calls, 0);
}

#[tokio::test]
async fn master_without_body_virtual_lookup() {
    let mut world = World::new(None);
    world.master_key = Some(String::from("sk-master"));
    let error = world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            None,
            Some("sk-master"),
        )
        .await
        .err()
        .expect("a bodyless master target takes the lookup path");
    assert_eq!(http(&error).0, 404);
    assert_eq!(world.state().lookups, [hash_token("sk-master")]);
    assert_eq!(world.state().master_calls, 0);
}

#[tokio::test]
async fn substring_sk_hashing() {
    let world = World::new(None);
    let error = world
        .run(&caller("user-1", None), None, Some("abc-sk-xyz"))
        .await
        .err()
        .expect("no row answers");
    assert_eq!(http(&error).0, 404);
    assert_eq!(world.state().lookups, [hash_token("abc-sk-xyz")]);
}

#[tokio::test]
async fn missing_target_redacts_secret() {
    let world = World::new(None);
    let error = world
        .run(&caller("user-1", None), None, Some("sk-super-secret"))
        .await
        .err()
        .expect("no row answers");
    let (status, message) = http(&error);
    assert_eq!(status, 404);
    assert!(message.contains("[REDACTED]"));
    assert!(!message.contains("sk-super-secret"));
}

#[tokio::test]
async fn guardrail_opt_out_denied() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut data = body(&[
        key("hash"),
        ("disable_global_guardrails", JsonData::Bool(true)),
    ]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), None)
        .await
        .err()
        .expect("a non-admin cannot opt out");
    assert_eq!(http(&error).0, 403);
}

#[tokio::test]
async fn non_owner_not_team_admin_403() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let error = world
        .run(&caller("other-user", None), None, Some("hash"))
        .await
        .err()
        .expect("a different user cannot regenerate");
    assert_eq!(
        http(&error),
        (
            403,
            String::from("You are not authorized to regenerate this key")
        )
    );
}

#[tokio::test]
async fn allowed_owner_or_team_admin() {
    let personal = World::new(Some(row(Some("user-1"), None)));
    personal
        .run(&caller("user-1", None), None, Some("hash"))
        .await
        .expect("the owner regenerates a personal key");
    let database = TestDatabase::start().await;
    seed_team(
        &database,
        "team-1",
        r#"[{"user_id":"team-admin","role":"admin"}]"#,
        None,
    )
    .await;
    let stores = database.stores();
    let world = World::new(Some(row(Some("owner"), Some("team-1")))).with_teams(team_lookup(
        &stores,
        30.0,
        TaskTracker::new(),
    ));
    world
        .run(&caller("team-admin", None), None, Some("hash"))
        .await
        .expect("a team admin regenerates a team key");
    database.close().await;
}

// get_litellm_internal_jobs_user_api_key_auth is not the owner and not an admin, yet can_modify lets it through
#[tokio::test]
async fn internal_job_regenerates_another_users_key() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut internal = caller("system", None);
    internal.api_key = Some(SecretString::from("litellm_internal_jobs"));
    world
        .run(&internal, None, Some("hash"))
        .await
        .expect("the internal jobs caller regenerates another user's key");
}

async fn seed_team(
    database: &TestDatabase,
    team_id: &str,
    members_with_roles: &str,
    permissions: Option<&str>,
) {
    let metadata = permissions.unwrap_or("{}");
    database
        .client()
        .await
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "members_with_roles", "admins", "members", "models", "metadata")
               VALUES ($1, $2::text::jsonb, ARRAY[]::TEXT[], ARRAY[]::TEXT[], ARRAY[]::TEXT[], $3::text::jsonb)"#,
            &[&team_id, &members_with_roles, &metadata],
        )
        .await
        .expect("the team row seeds");
}

#[tokio::test]
async fn team_member_missing_permission() {
    let database = TestDatabase::start().await;
    seed_team(
        &database,
        "team-1",
        r#"[{"user_id":"member","role":"user"}]"#,
        None,
    )
    .await;
    let stores = database.stores();
    let world = World::new(Some(row(Some("owner"), Some("team-1")))).with_teams(team_lookup(
        &stores,
        30.0,
        TaskTracker::new(),
    ));
    let error = world
        .run(&caller("member", None), None, Some("hash"))
        .await
        .err()
        .expect("a member without the route permission is refused");
    let CaughtFailure::Proxy(proxy) = error else {
        panic!("a member without the route permission raises the team member ProxyException");
    };
    assert_eq!(proxy.code, "401");
    assert_eq!(proxy.param.as_deref(), Some("/key/regenerate"));
    assert_eq!(proxy.error_type, "team_member_permission_error");
    database.close().await;
}

// get_team_object without a database is the plain exception LiteLLM's handler maps, not a 404 for a missing team
#[tokio::test]
async fn team_lookup_without_database_is_an_exception() {
    let world = World::new(Some(row(Some("owner"), Some("team-1"))));
    let error = world
        .run(&caller("owner", None), None, Some("hash"))
        .await
        .err()
        .expect("the team lookup fails before ownership is decided");
    let CaughtFailure::Failure { message, .. } = error else {
        panic!("a lookup without a database is a plain exception");
    };
    assert!(message.contains("No DB Connected"));
}

#[tokio::test]
async fn preset_does_not_write_routes() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut data = body(&[("key_type", text("llm_api"))]);
    world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            Some("hash"),
        )
        .await
        .expect("the preset check passes");
    assert!(data.base.key_fields.allowed_routes.is_none());
    assert!(world.recorder.names().contains(&"update_token"));
}

// B892's safe-preset recheck: the management preset is not one of the two buckets a non-admin may derive
#[tokio::test]
async fn key_type_preset_cannot_widen_a_non_admin() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut data = body(&[("key_type", text("management"))]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), Some("hash"))
        .await
        .err()
        .expect("a non-admin cannot take the management preset");
    assert_eq!(http(&error).0, 403);
}

#[tokio::test]
async fn empty_groups_skip_resource_branch() {
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut data = body(&[("access_group_ids", JsonData::Array(Vec::new()))]);
    world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            Some("hash"),
        )
        .await
        .expect("an empty group list alone skips the branch");
    assert!(world.state().grants.is_empty());
}

#[tokio::test]
async fn existing_team_resource_check_order() {
    let database = TestDatabase::start().await;
    seed_team(
        &database,
        "team-1",
        r#"[{"user_id":"owner","role":"admin"}]"#,
        None,
    )
    .await;
    let stores = database.stores();
    let world = World::new(Some(row(Some("owner"), Some("team-1")))).with_teams(team_lookup(
        &stores,
        30.0,
        TaskTracker::new(),
    ));
    let mut data = body(&[("access_group_ids", JsonData::Array(vec![text("group-1")]))]);
    world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            Some("hash"),
        )
        .await
        .expect("the team and grants resolve");
    assert_eq!(world.state().grants, ["mcp", "search", "vector"]);
    database.close().await;
}

#[tokio::test]
async fn mcp_normalization_forwarded() {
    let mut world = World::new(Some(row(Some("user-1"), None)));
    world.normalize_mcp = true;
    let mut data = body(&[("object_permission", JsonData::Object(BTreeMap::new()))]);
    world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            Some("hash"),
        )
        .await
        .expect("the MCP normalization is written back");
    assert!(world.state().search_saw_normalized);
    let permission = data
        .base
        .base
        .object_permission
        .as_ref()
        .and_then(Option::as_ref)
        .expect("the normalized permission is stored in the request");
    assert_eq!(
        permission.mcp_servers.as_ref().and_then(Option::as_ref),
        Some(&vec![String::from("srv-1")])
    );
}

#[tokio::test]
async fn changed_by_to_write() {
    let mut world = World::new(Some(row(Some("user-1"), None)));
    world.changed_by = Some(String::from("admin@example.com"));
    world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            None,
            Some("hash"),
        )
        .await
        .expect("the header reaches the write");
    assert_eq!(
        world.recorder.queued_changed_by(),
        Some(String::from("admin@example.com"))
    );
}

#[tokio::test]
async fn route_exception_shapes() {
    let mut world = World::new(None);
    world.master_key = Some(String::from("sk-master"));
    world.master_error = Some(CaughtFailure::Http {
        status: 418,
        detail: DetailValue::Text(String::from("teapot")),
    });
    let mut data = body(&[
        (key("sk-master")),
        ("new_master_key", text("sk-new-master")),
    ]);
    let error = world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            None,
        )
        .await
        .err()
        .expect("the master rotation failure surfaces");
    assert_eq!(http(&error), (418, String::from("teapot")));
    let mut lookup_world = World::new(None);
    lookup_world.lookup = RowLookup::Fails;
    let lookup_error = lookup_world
        .run(&caller("user-1", None), None, Some("hash"))
        .await
        .err()
        .expect("a row read failure surfaces");
    let CaughtFailure::Failure { message, .. } = lookup_error else {
        panic!("a plain exception is a Failure");
    };
    assert!(message.contains("No DB Connected"));
}

// The three raw-body guards run before the premium gate, so they answer even without a database.
#[tokio::test]
async fn raw_routes_permission_before_license() {
    let mut world = World::new(None);
    world.has_database = false;
    let mut data = body(&[
        key("sk-target"),
        ("allowed_routes", JsonData::Array(Vec::new())),
    ]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), None)
        .await
        .err()
        .expect("a non-admin cannot set allowed_routes");
    assert_eq!(http(&error).0, 403);
}

#[tokio::test]
async fn passthrough_permission_before_license() {
    let mut world = World::new(None);
    world.has_database = false;
    let mut data = body(&[
        key("sk-target"),
        (
            "allowed_passthrough_routes",
            JsonData::Array(vec![text("/v1/chat")]),
        ),
    ]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), None)
        .await
        .err()
        .expect("a non-admin cannot set passthrough routes");
    assert_eq!(http(&error).0, 403);
}

#[tokio::test]
async fn permissions_before_license() {
    let mut world = World::new(None);
    world.has_database = false;
    let mut data = body(&[
        key("sk-target"),
        ("permissions", JsonData::Object(BTreeMap::new())),
    ]);
    let error = world
        .run(&caller("user-1", None), Some(&mut data), None)
        .await
        .err()
        .expect("a non-admin cannot set permissions");
    assert_eq!(http(&error).0, 403);
}

#[tokio::test]
async fn master_rotation_response() {
    let mut world = World::new(None);
    world.master_key = Some(String::from("sk-master"));
    let mut data = body(&[key("sk-master"), ("new_master_key", text("sk-new-master"))]);
    let response = world
        .run(
            &caller("admin", Some(UserRole::ProxyAdmin)),
            Some(&mut data),
            None,
        )
        .await
        .expect("the master branch rotates the configured master key");
    assert_eq!(world.state().master_calls, 1);
    let response_key = response
        .response
        .key
        .as_ref()
        .and_then(Option::as_ref)
        .expect("the response carries the replacement key");
    assert_eq!(response_key.expose_secret(), "sk-new-master");
    let token = response
        .response
        .token
        .as_ref()
        .and_then(Option::as_ref)
        .expect("the response carries the replacement token");
    assert_eq!(token.expose_secret(), "sk-new-master");
    assert_eq!(
        response.response.key_name,
        Some(Some(String::from("sk-new-master")))
    );
    // the master branch sends an explicit JSON null, which double_option keeps apart from an absent field
    assert_eq!(response.response.expires, Some(None));
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    seed_stored(&database, "hash-due", "user-1").await;
    let store = database.store();
    let world = World::new(None);
    let rows = super::postgres::PostgresKeyRows { store: &store };
    let found = KeyRows::find(&rows, "hash-due")
        .await
        .expect("the pinned row reads")
        .expect("the pinned row is there");
    assert_eq!(found.user_id.as_deref(), Some("user-1"));
    assert_eq!(
        found.token.as_ref().map(ExposeSecret::expose_secret),
        Some("hash-due")
    );
    assert!(
        KeyRows::find(&rows, "hash-missing")
            .await
            .expect("the miss reads")
            .is_none()
    );
    let response = Box::pin(regenerate_row(
        &world,
        &rows,
        &world.recorder,
        Some("hash-due"),
        None,
    ))
    .await
    .expect("the pinned row regenerates");
    assert!(response.response.token_id.is_some());
    database.close().await;
}

async fn seed_stored(database: &TestDatabase, token: &str, user_id: &str) {
    database
        .client()
        .await
        .execute(
            // the row decoder rejects the fixture's nullable models column, so the seed names the empty list
            r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "user_id", "metadata", "models")
               VALUES ($1, $2, '{}'::jsonb, ARRAY[]::TEXT[])"#,
            &[&token, &user_id],
        )
        .await
        .expect("the stored key row seeds");
}

#[tokio::test]
async fn postgres_failure_effects() {
    let database = TestDatabase::start().await;
    seed_stored(&database, "hash-due", "user-1").await;
    let store = database.store();
    let world = World::new(Some(row(Some("user-1"), None)));
    let mut effects = DbEffects::new(store, instant());
    effects.failure = Some(Failure::UpdateColumn);
    let mut data = body(&[]);
    let error = Box::pin(regenerate_row(
        &world,
        &world,
        &effects,
        Some("hash-due"),
        Some(&mut data),
    ))
    .await
    .err()
    .expect("the injected write failure surfaces");
    assert!(matches!(error, CaughtFailure::Failure { .. }));
    let row = database
        .client()
        .await
        .query_opt(
            r#"SELECT "token" FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#,
            &[&"hash-due"],
        )
        .await
        .expect("the stored row still reads")
        .expect("the stored row is untouched");
    let token: String = row.get(0);
    assert_eq!(token, "hash-due");
    database.close().await;
}

// One regeneration through the production flow: the world's settings and clock, the given rows and effects.
async fn regenerate_row(
    world: &World,
    rows: &dyn KeyRows,
    effects: &dyn RotationEffects,
    path_key: Option<&str>,
    data: Option<&mut RegenerateKeyRequest>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let regeneration_caller = caller("user-1", None);
    let regeneration_principal = principal(false);
    let settings = world_settings(world);
    let time = world_time(world);
    regenerate_key(
        &EarlyDeps {
            caller: &regeneration_caller,
            principal: &regeneration_principal,
            master: world,
            master_key: None,
            has_database: true,
        },
        Some(&DatabaseDeps {
            rows,
            teams: &world.teams,
            grants: world,
            effects,
            settings: &settings,
            time: &time,
            changed_by: None,
        }),
        path_key,
        data,
    )
    .await
}

fn world_settings(world: &World) -> RotationSettings<'_> {
    RotationSettings {
        config: &world.config,
        upperbounds: None,
        policy: &world.policy,
        randomness: &world.randomness,
    }
}

fn world_time(world: &World) -> RotationTime<'_> {
    RotationTime {
        now: world.now,
        reset: &world.reset,
        timezone: None,
        database: &world.tz,
    }
}
