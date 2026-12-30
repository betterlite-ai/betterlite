#![cfg(test)]
#![allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "each scenario states one LiteLLM behavior end to end against a real database"
)]

use std::collections::BTreeSet;
use std::sync::Mutex;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::model_block::reload::WriteReload;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_team_assignment::types::{PatchSources, TeamAssignment};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::team_models::store::{PostgresTeamModels, TeamModelStore};

use super::super::error::{DB_NOT_CONNECTED, HttpDetail, PatchFailure};
use super::super::request::decode;
use super::super::service::{Dependencies, patch_stored_model};
use super::super::store::PostgresPatchStore;
use super::support::{
    FakeAudit, FakeCache, FakePolicy, FakeReload, FakeRename, FakeTeamRows, Flag, NoLive,
    NoLoadedCatalog, TestRouter, access, cipher, object, proxy_admin, sealed, text,
};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    postgres: PostgresFixture,
    pool: Pool,
    store: PostgresStore,
    availability: Availability,
}

impl Database {
    async fn new() -> Self {
        let url = Environment::parse_from(["b835-model-patch-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
        let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the database fixture");
        let pool = Pool::builder(Manager::new(
            postgres
                .options
                .url
                .expose_secret()
                .parse()
                .expect("the database url"),
            NoTls,
        ))
        .max_size(1)
        .build()
        .expect("the database pool");
        let store = PostgresStore {
            pool: Some(pool.clone()),
        };
        Self {
            postgres,
            pool,
            store,
            availability: Availability::default(),
        }
    }

    fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: &self.store,
            reader: &self.store,
            availability: &self.availability,
        }
    }

    fn patch_store(&self) -> PostgresPatchStore<'_> {
        PostgresPatchStore::new(
            Some(self.client()),
            redis_config_change_publisher::<TableError>(None),
            cipher(),
        )
    }

    fn teams(&self) -> PostgresTeamModels<'_> {
        PostgresTeamModels { store: &self.store }
    }

    async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.expect("the database connection");
        client.batch_execute(sql).await.expect("the statement runs");
    }

    async fn insert(
        &self,
        model_id: &str,
        model_name: &str,
        params: &JsonObject,
        info: &JsonObject,
    ) {
        let client = self.pool.get().await.expect("the database connection");
        let params_json =
            serde_json::to_string(&Json::Object(params.clone())).expect("the params encode");
        let info_json =
            serde_json::to_string(&Json::Object(info.clone())).expect("the info encodes");
        client
            .execute(
                "INSERT INTO \"LiteLLM_ProxyModelTable\" \
                 (model_id, model_name, litellm_params, model_info, created_by, updated_by) \
                 VALUES ($1, $2, $3::text::jsonb, $4::text::jsonb, 'seed', 'seed')",
                &[&model_id, &model_name, &params_json, &info_json],
            )
            .await
            .expect("the row inserts");
    }

    async fn count(&self, model_id: &str) -> i64 {
        let client = self.pool.get().await.expect("the database connection");
        client
            .query_one(
                "SELECT count(*) FROM \"LiteLLM_ProxyModelTable\" WHERE model_id = $1",
                &[&model_id],
            )
            .await
            .expect("the count runs")
            .get(0)
    }

    async fn field(&self, column: &str, model_id: &str) -> Option<String> {
        let sql =
            format!("SELECT {column}::TEXT FROM \"LiteLLM_ProxyModelTable\" WHERE model_id = $1");
        let client = self.pool.get().await.expect("the database connection");
        client
            .query_opt(&sql, &[&model_id])
            .await
            .expect("the field read runs")
            .map(|row| row.get(0))
    }

    async fn params(&self, model_id: &str) -> JsonObject {
        let stored = self
            .field("litellm_params", model_id)
            .await
            .expect("the params are stored");
        serde_json::from_str(&stored).expect("the params decode")
    }

    async fn teardown(self) {
        self.pool.close();
        self.postgres
            .close_async()
            .await
            .expect("the fixture teardown");
    }
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-10T01:02:03.456Z")
        .expect("the clock parses")
        .with_timezone(&Utc)
}

pub(crate) fn catalog(ids: &[&str]) -> CatalogHandle {
    let mut deployment = DeploymentCatalog::default();
    for id in ids {
        let mut info = JsonObject::new();
        info.insert("id".to_owned(), text(id));
        let mut params = JsonObject::new();
        params.insert("model".to_owned(), text("openai/gpt-4o"));
        deployment.push(DeploymentSpec {
            model_name: (*id).to_owned(),
            litellm_params: params,
            model_info: info,
            extra: JsonObject::new(),
        });
    }
    CatalogHandle::from_pointee(deployment)
}

struct World<'db> {
    store: PostgresPatchStore<'db>,
    teams_store: PostgresTeamModels<'db>,
    team_rows: FakeTeamRows,
    team_access: TeamAccess,
    cache: FakeCache,
    policy: FakePolicy,
    rename: FakeRename,
    audit: FakeAudit,
    caller: TeamCaller,
    member_router: bool,
    catalog: Option<CatalogHandle>,
}

impl<'db> World<'db> {
    fn new(db: &'db Database, teams: &[&str]) -> Self {
        Self {
            store: db.patch_store(),
            teams_store: db.teams(),
            team_rows: FakeTeamRows::with_teams(teams),
            team_access: access(),
            cache: FakeCache,
            policy: FakePolicy::default(),
            rename: FakeRename::default(),
            audit: FakeAudit::default(),
            caller: proxy_admin(),
            member_router: false,
            catalog: None,
        }
    }

    async fn patch(
        &self,
        body: &str,
        reload: &mut dyn WriteReload,
    ) -> Result<super::super::store::StoredRow, PatchFailure> {
        let request = decode(body.as_bytes()).expect("the request decodes");
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: &self.team_access,
        };
        let team_store: &dyn TeamModelStore = &self.teams_store;
        let teams = TeamAssignment {
            store: Some(team_store),
            deployments: None,
            access: Some(&self.team_access),
            cache: &self.cache,
            caller: &self.caller,
        };
        let attribution = Flag { enabled: true };
        let codec = cipher();
        let sources = PatchSources {
            cipher: &codec,
            live: &NoLive,
            loaded: &NoLoadedCatalog,
            attribution: &attribution,
        };
        let router = self.member_router.then_some(TestRouter { refusal: None });
        let dependencies = Dependencies {
            store: &self.store,
            store_model_in_db: true,
            general_settings: None,
            config_model_ids: &[],
            teams,
            model_write: &write_access,
            sources,
            policy: &self.policy,
            member_router: router.as_ref(),
            rename: &self.rename,
            audit: &self.audit,
            catalog: self.catalog.as_ref(),
            environment: None,
            now: now(),
        };
        patch_stored_model("m-1", &request, &self.caller, &dependencies, reload).await
    }
}

fn id_row(team_id: Option<&str>) -> JsonObject {
    let mut info = object(r#"{"id":"m-1"}"#);
    if let Some(team) = team_id {
        info.insert("team_id".to_owned(), text(team));
    }
    info
}

async fn seed(db: &Database, team_id: Option<&str>, credential: Option<&str>) {
    let mut params = object(r#"{"model":"openai/gpt-4o"}"#);
    if let Some(name) = credential {
        params.insert("litellm_credential_name".to_owned(), text(&sealed(name)));
    }
    db.insert("m-1", "alias", &params, &id_row(team_id)).await;
}

async fn patch_preserves_secret() {
    let db = Database::new().await;
    seed(&db, None, Some("shared-openai")).await;
    let before = db.params("m-1").await;
    let seeded = match before.get("litellm_credential_name") {
        Some(Json::Text(value)) => value.clone(),
        other => panic!("the seeded credential is sealed text, not {other:?}"),
    };
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    let row = world
        .patch(r#"{"litellm_params":{"temperature":0.2}}"#, &mut reload)
        .await
        .expect("the patch is stored");
    let params = db.params("m-1").await;
    let stored = match params.get("litellm_credential_name") {
        Some(Json::Text(value)) => value.clone(),
        other => panic!("the credential stays sealed text, not {other:?}"),
    };
    let temperature: Json = serde_json::from_str("0.2").expect("the rate is JSON");
    assert_eq!(params.get("temperature"), Some(&temperature));
    assert_eq!(stored, seeded, "the stored secret is untouched");
    assert_eq!(row.deployment.model_name, "alias");
    let stored_info = db
        .field("model_info", "m-1")
        .await
        .expect("the info is stored");
    let info: JsonObject = serde_json::from_str(&stored_info).expect("the info decodes");
    assert!(
        !info.contains_key("member_auto_router"),
        "a standard patch marks no member router: {info:?}"
    );
    db.teardown().await;
}

async fn clear_credential() {
    let db = Database::new().await;
    seed(&db, None, Some("shared-openai")).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"litellm_params":{"litellm_credential_name":null}}"#,
            &mut reload,
        )
        .await
        .expect("a null detaches the credential");
    let params = db.params("m-1").await;
    assert!(
        !params.contains_key("litellm_credential_name")
            || matches!(params.get("litellm_credential_name"), Some(Json::Null)),
        "the credential is detached: {params:?}"
    );
    db.teardown().await;
}

async fn actor_and_updated_at() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let before = db.params("m-1").await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(r#"{"litellm_params":{"temperature":0.5}}"#, &mut reload)
        .await
        .expect("the admin patch is stored");
    assert_eq!(
        db.field("updated_by", "m-1").await.as_deref(),
        Some("admin-user"),
        "the row records the caller"
    );
    let updated_at = db
        .field("updated_at", "m-1")
        .await
        .expect("the timestamp is stored");
    assert!(updated_at.contains("01:02:03.456"), "{updated_at}");
    assert_eq!(
        db.field("created_by", "m-1").await.as_deref(),
        Some("seed"),
        "created_by keeps the seeder"
    );
    assert_eq!(before.get("model"), db.params("m-1").await.get("model"));
    db.teardown().await;
}

// A caller with no user_id records LiteLLM's proxy admin name as the actor.
async fn admin_name_fallback() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World {
        caller: super::support::caller("", Some(UserRole::ProxyAdmin)),
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(r#"{"litellm_params":{"temperature":0.2}}"#, &mut reload)
        .await
        .expect("the admin patch is stored");
    assert_eq!(
        db.field("updated_by", "m-1").await.as_deref(),
        Some("default_user_id")
    );
    db.teardown().await;
}

async fn rename_sync_in_order() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(r#"{"model_name":"renamed"}"#, &mut reload)
        .await
        .expect("the rename is stored");
    assert_eq!(
        db.field("model_name", "m-1").await.as_deref(),
        Some("renamed")
    );
    assert_eq!(
        world.rename.calls(),
        vec![(
            String::from("m-1"),
            String::from("alias"),
            String::from("renamed")
        )]
    );
    db.teardown().await;
}

async fn no_op_rename_skips_sync() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(r#"{"model_name":"alias"}"#, &mut reload)
        .await
        .expect("the same name is stored");
    assert!(world.rename.calls().is_empty(), "no rename sync runs");
    db.teardown().await;
}

async fn rewritten_team_name_skips_sync() {
    let db = Database::new().await;
    db.execute("INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ('team-2')")
        .await;
    seed(&db, None, None).await;
    let world = World::new(&db, &["team-2"]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"model_name":"public-name","model_info":{"team_id":"team-2"}}"#,
            &mut reload,
        )
        .await
        .expect("the team model is stored");
    let stored = db
        .field("model_name", "m-1")
        .await
        .expect("the name is stored");
    assert!(stored.starts_with("model_name_team-2_"), "{stored}");
    assert!(
        world.rename.calls().is_empty(),
        "the rewritten name syncs nothing"
    );
    db.teardown().await;
}

async fn audit_event_fields() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(r#"{"model_name":"renamed"}"#, &mut reload)
        .await
        .expect("the rename is stored");
    let entries = world.audit.entries();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.model_id, "m-1");
    assert_eq!(entry.litellm_changed_by.as_deref(), Some("admin-user"));
    let before: Json = serde_json::from_str(&entry.before_value).expect("the before value is JSON");
    let after: Json = serde_json::from_str(&entry.after_value).expect("the after value is JSON");
    let Json::Object(before_fields) = before else {
        panic!("the before value is an object");
    };
    let Json::Object(after_fields) = after else {
        panic!("the after value is an object");
    };
    assert_eq!(before_fields.get("model_name"), Some(&text("alias")));
    let Some(Json::Object(before_info)) = before_fields.get("model_info") else {
        panic!("the before value carries the deployment's model_info");
    };
    assert_eq!(before_info.get("id"), Some(&text("m-1")));
    assert_eq!(before_info.get("db_model"), Some(&Json::Bool(false)));
    assert_eq!(
        before_info.get("member_auto_router"),
        Some(&Json::Bool(false))
    );
    assert_eq!(after_fields.get("model_name"), Some(&text("renamed")));
    assert_eq!(after_fields.get("updated_by"), Some(&text("admin-user")));
    assert!(
        after_fields.contains_key("updated_at"),
        "the dump keeps the stamp"
    );
    db.teardown().await;
}

pub(crate) async fn pinned_rows() {
    pinned_preflight().await;
    pinned_write_effects().await;
}

async fn pinned_preflight() {
    patch_preserves_secret().await;
    clear_credential().await;
    actor_and_updated_at().await;
    admin_name_fallback().await;
}

async fn pinned_write_effects() {
    rename_sync_in_order().await;
    no_op_rename_skips_sync().await;
    rewritten_team_name_skips_sync().await;
    audit_event_fields().await;
}

async fn preflight_no_write() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World {
        policy: FakePolicy {
            credential: Some(super::support::CredentialRefusal::NotFound(String::from(
                "missing",
            ))),
            strategy: false,
            marker: super::super::ports::MemberMarker::Unchanged,
        },
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload::live(&["m-1"]);
    world
        .patch(
            r#"{"litellm_params":{"litellm_credential_name":"missing"}}"#,
            &mut reload,
        )
        .await
        .expect_err("an unknown credential is refused");
    assert_eq!(reload.calls, 0, "the preflight stops before the reload");
    assert_eq!(
        db.field("updated_at", "m-1").await.as_deref(),
        db.field("created_at", "m-1").await.as_deref()
    );
    assert_eq!(db.params("m-1").await.get("temperature"), None);
    db.teardown().await;
}

// The team row the patch names is missing from the database: the row write lands, the grant does not.
async fn grant_failure_keeps_row() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World {
        team_rows: FakeTeamRows::with_teams(&["team-2"]),
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(r#"{"model_info":{"team_id":"team-2"}}"#, &mut reload)
        .await
        .expect_err("the team grant finds no team");
    match failure {
        PatchFailure::Http(http) => {
            assert_eq!(http.status, StatusCode::NOT_FOUND);
            assert!(matches!(
                &http.detail,
                HttpDetail::Error(detail) if detail.contains("team-2")
            ));
        }
        PatchFailure::Proxy(exception) => {
            panic!("a missing team answers an HTTPException, not {exception:?}")
        }
    }
    let stored = db
        .field("model_name", "m-1")
        .await
        .expect("the row wrote before the grant");
    assert!(stored.starts_with("model_name_team-2_"), "{stored}");
    assert_eq!(reload.calls, 0, "the failure stops before the reload");
    db.teardown().await;
}

async fn rename_sync_failure_keeps_row() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World {
        rename: FakeRename {
            calls: Mutex::new(Vec::new()),
            fail: true,
        },
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch(r#"{"model_name":"renamed"}"#, &mut reload)
        .await
        .expect_err("the rename sync fails after the write");
    let message = match failure {
        PatchFailure::Proxy(exception) => exception.message,
        PatchFailure::Http(http) => {
            panic!("the outer catch answers a ProxyException, not {http:?}")
        }
    };
    assert!(message.starts_with("Error updating model:"), "{message}");
    assert_eq!(
        db.field("model_name", "m-1").await.as_deref(),
        Some("renamed"),
        "the committed row keeps the new name"
    );
    assert_eq!(world.audit.entries().len(), 0);
    db.teardown().await;
}

async fn clear_cache_failure_before_audit() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload::failing();
    let failure = world
        .patch(r#"{"model_name":"renamed"}"#, &mut reload)
        .await
        .expect_err("no reload report leaves the written model unserved");
    match failure {
        PatchFailure::Proxy(exception) => {
            assert_eq!(exception.code, "500", "the verdict is the outer 500");
        }
        PatchFailure::Http(http) => {
            panic!("the missing reload report answers a ProxyException, not {http:?}")
        }
    }
    assert_eq!(reload.calls, 1, "the reload runs before the audit event");
    assert_eq!(world.audit.entries().len(), 1, "the audit still goes out");
    db.teardown().await;
}

async fn degraded_reload_after_audit() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let world = World::new(&db, &[]);
    let mut reload = FakeReload {
        outcome: ReconcileOutcome {
            still_desired: Some(BTreeSet::from(["m-1".to_owned()])),
            live_after: Some(BTreeSet::new()),
        },
        calls: 0,
    };
    let failure = world
        .patch(r#"{"litellm_params":{"temperature":0.5}}"#, &mut reload)
        .await
        .expect_err("the written model is not served");
    match failure {
        PatchFailure::Proxy(exception) => {
            assert_eq!(exception.code, "500");
            assert_eq!(exception.error_type, "internal_server_error");
            assert!(exception.message.contains("m-1"), "{}", exception.message);
        }
        PatchFailure::Http(http) => {
            panic!("a degraded reload answers a ProxyException, not {http:?}")
        }
    }
    assert_eq!(world.audit.entries().len(), 1);
    assert_eq!(db.count("m-1").await, 1, "the row stays written");
    db.teardown().await;
}

async fn collateral_serving_loss() {
    let db = Database::new().await;
    seed(&db, None, None).await;
    let catalog = catalog(&["m-1", "other-1"]);
    let world = World {
        catalog: Some(catalog),
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload {
        outcome: ReconcileOutcome {
            still_desired: None,
            live_after: Some(BTreeSet::from(["m-1".to_owned()])),
        },
        calls: 0,
    };
    let failure = world
        .patch(r#"{"litellm_params":{"temperature":0.5}}"#, &mut reload)
        .await
        .expect_err("another deployment stops being served");
    match failure {
        PatchFailure::Proxy(exception) => {
            assert!(
                exception.message.contains("other-1"),
                "{}",
                exception.message
            );
        }
        PatchFailure::Http(http) => {
            panic!("collateral loss answers a ProxyException, not {http:?}")
        }
    }
    assert_eq!(world.audit.entries().len(), 1);
    db.teardown().await;
}

// A store with no database client: the first gate answers db_not_connected before any read.
async fn no_client_gate() {
    let db = Database::new().await;
    let world = World {
        store: PostgresPatchStore::new(
            None,
            redis_config_change_publisher::<TableError>(None),
            cipher(),
        ),
        ..World::new(&db, &[])
    };
    let mut reload = FakeReload::live(&["m-1"]);
    let failure = world
        .patch("{}", &mut reload)
        .await
        .expect_err("no database client refuses the patch");
    match failure {
        PatchFailure::Http(http) => {
            assert_eq!(http.status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                http.detail,
                HttpDetail::Error(String::from(DB_NOT_CONNECTED))
            );
        }
        PatchFailure::Proxy(exception) => {
            panic!("a missing client answers the HTTPException, not {exception:?}")
        }
    }
    assert_eq!(reload.calls, 0, "nothing reloads");
    db.teardown().await;
}

pub(crate) async fn failure_effects() {
    failure_preflight().await;
    failure_reload().await;
}

async fn failure_preflight() {
    no_client_gate().await;
    preflight_no_write().await;
    grant_failure_keeps_row().await;
    rename_sync_failure_keeps_row().await;
}

async fn failure_reload() {
    clear_cache_failure_before_audit().await;
    degraded_reload_after_audit().await;
    collateral_serving_loss().await;
}
