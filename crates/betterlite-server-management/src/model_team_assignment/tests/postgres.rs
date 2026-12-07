#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each scenario states one LiteLLM behavior end to end against a real database"
)]

use std::collections::BTreeSet;
use std::time::Duration;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::model_secrets::ModelSecretsError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;
use tokio_postgres::NoTls;

use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_write_fields::access::ModelWriteAccess;
use crate::team_model_cleanup::deployments::DeploymentRows;

use super::super::add::{add_model_to_db, add_team_model_to_db};
use super::super::delete::{CONFIG_OBJECT_TYPE, delete_team_models};
use super::super::error::ModelTeamAssignmentError;
use super::super::existing::update_existing_assignment;
use super::super::store::{PostgresModelTable, PostgresTeamDeletion};
use super::super::team_update::update_team_model_in_db;
use super::super::types::{
    DeleteEffects, ModelWriter, StoredDeployment, TeamAssignment, TeamUpdateContext,
    UpdateDeployment,
};
use super::support::{
    FakeCache, FakeCatalog, FakeDeployments, FakeModelTable, FakePublisher, FakeRouter, FakeStore,
    FakeTeamRows, MergeSources, access, deployment_row, failing_cipher, number, object, opened,
    proxy_admin, text,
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
    pub(crate) async fn new() -> Self {
        let url = Environment::parse_from(["b836-model-team-assignment-tests"])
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

    fn table(&self) -> PostgresModelTable<'_> {
        PostgresModelTable::new(
            Some(self.client()),
            redis_config_change_publisher::<TableError>(None),
            super::support::cipher(),
        )
    }

    fn deletion(&self) -> PostgresTeamDeletion<'_> {
        PostgresTeamDeletion {
            client: Some(self.client()),
        }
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
        let sql = format!("SELECT {column} FROM \"LiteLLM_ProxyModelTable\" WHERE model_id = $1");
        let client = self.pool.get().await.expect("the database connection");
        client
            .query_opt(&sql, &[&model_id])
            .await
            .expect("the field read runs")
            .map(|row| row.get(0))
    }

    pub(crate) async fn teardown(self) {
        self.pool.close();
        self.postgres
            .close_async()
            .await
            .expect("the fixture teardown");
    }
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn model_row(
    id: &str,
    team_id: &str,
    public: Option<&str>,
) -> (String, String, JsonObject, JsonObject) {
    let mut info = object(vec![("team_id", text(team_id))]);
    if let Some(public_name) = public {
        info.insert("team_public_model_name".to_owned(), text(public_name));
    }
    (
        id.to_owned(),
        format!("model_name_{team_id}_{id}"),
        object(vec![("model", text("m"))]),
        info,
    )
}

async fn seed(db: &Database, id: &str, team_id: &str, public: Option<&str>) {
    let (model_id, model_name, params, info) = model_row(id, team_id, public);
    db.insert(&model_id, &model_name, &params, &info).await;
}

fn deployment(id: &str, model_name: &str, team: Option<&str>) -> JsonObject {
    let mut info = object(vec![("id", text(id))]);
    if let Some(owner) = team {
        info.insert("team_id".to_owned(), text(owner));
    }
    object(vec![
        ("model_name", text(model_name)),
        (
            "litellm_params",
            Json::Object(object(vec![
                ("model", text("openai/gpt-4o")),
                ("api_key", text("sk-secret")),
            ])),
        ),
        ("model_info", Json::Object(info)),
    ])
}

// A database, its table, a team store and the cipher, writer and assignment the add path consumes.
struct AssignmentWorld<'db> {
    table: PostgresModelTable<'db>,
    store: FakeStore,
    cache: FakeCache,
    access: TeamAccess,
    caller: TeamCaller,
    cipher: DbCipher,
}

impl<'db> AssignmentWorld<'db> {
    fn new(db: &'db Database, store: FakeStore) -> Self {
        Self {
            table: db.table(),
            store,
            cache: FakeCache::default(),
            access: access(),
            caller: proxy_admin(),
            cipher: super::support::cipher(),
        }
    }

    fn writer(&self) -> ModelWriter<'_> {
        ModelWriter {
            table: &self.table,
            slot: None,
            cipher: &self.cipher,
            new_master_key: None,
            actor: None,
        }
    }

    fn teams<'world>(
        &'world self,
        deployments: Option<&'world dyn DeploymentRows>,
    ) -> TeamAssignment<'world, FakeStore> {
        TeamAssignment {
            store: Some(&self.store),
            deployments,
            access: Some(&self.access),
            cache: &self.cache,
            caller: &self.caller,
        }
    }
}

// The same world plus the team rows and merge sources the update path authorizes and merges through.
struct UpdateWorld<'db> {
    assignment: AssignmentWorld<'db>,
    rows: FakeTeamRows,
    sources: MergeSources,
}

impl<'db> UpdateWorld<'db> {
    fn new(db: &'db Database, store: FakeStore, team_id: &str) -> Self {
        Self {
            assignment: AssignmentWorld::new(db, store),
            rows: FakeTeamRows::with_team(team_id),
            sources: MergeSources::new(),
        }
    }

    async fn update(
        &self,
        db_model: &StoredDeployment,
        patch: &UpdateDeployment,
        deployments: Option<&dyn DeploymentRows>,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let write_access = ModelWriteAccess {
            teams: &self.rows,
            team_access: &self.assignment.access,
        };
        let context = TeamUpdateContext {
            writer: &self.assignment.table,
            model_write: &write_access,
        };
        let teams = self.assignment.teams(deployments);
        update_team_model_in_db(db_model, patch, &self.sources.sources(), &teams, &context).await
    }
}

async fn stored_row(db: &Database, id: &str) -> StoredDeployment {
    db.table()
        .read(id)
        .await
        .expect("the row reads")
        .expect("the row exists")
}

pub(crate) async fn encrypted_create(db: &Database) {
    let table = db.table();
    let cipher = super::support::cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: Some("creator"),
    };
    let row = add_model_to_db(&deployment("enc-1", "gpt-4o", None), &writer)
        .await
        .expect("the row is created");
    assert_eq!(row.model_name, "gpt-4o");
    let stored = stored_row(db, "enc-1").await;
    let Json::Text(model) = &stored.litellm_params["model"] else {
        panic!("the model parameter stays text");
    };
    let Json::Text(api_key) = &stored.litellm_params["api_key"] else {
        panic!("the api key stays text");
    };
    assert_ne!(model, "openai/gpt-4o");
    assert_eq!(
        opened(api_key).as_deref(),
        Some("sk-secret"),
        "the stored secret opens with the cipher key"
    );
    assert_eq!(opened(model).as_deref(), Some("openai/gpt-4o"));
    assert_eq!(
        db.field("created_by", "enc-1").await.as_deref(),
        Some("creator")
    );
    assert_eq!(
        db.field("updated_by", "enc-1").await.as_deref(),
        Some("creator")
    );
}

pub(crate) async fn actor_fallback(db: &Database) {
    let table = db.table();
    let cipher = super::support::cipher();
    let writer = ModelWriter {
        table: &table,
        slot: None,
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    add_model_to_db(&deployment("actor-1", "gpt-4o", None), &writer)
        .await
        .expect("the row is created");
    assert_eq!(
        db.field("created_by", "actor-1").await.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    assert_eq!(
        db.field("updated_by", "actor-1").await.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
}

pub(crate) async fn capability_slot_create(db: &Database) {
    let table = db.table();
    let slot = FakeModelTable::default();
    let cipher = super::support::cipher();
    let writer = ModelWriter {
        table: &table,
        slot: Some(&slot),
        cipher: &cipher,
        new_master_key: None,
        actor: None,
    };
    add_model_to_db(&deployment("slot-1", "gpt-4o", None), &writer)
        .await
        .expect("the slot creates the row");
    assert_eq!(slot.created().len(), 1);
    assert_eq!(db.count("slot-1").await, 0);
}

pub(crate) async fn no_team_no_create(db: &Database) {
    let world = AssignmentWorld::new(db, FakeStore::absent("team-none"));
    let row = add_team_model_to_db(
        &deployment("none-1", "gpt-4o", None),
        &world.writer(),
        &world.teams(None),
    )
    .await
    .expect("the record is judged");
    assert!(row.is_none());
    assert!(world.store.models().is_none());
    assert_eq!(db.count("none-1").await, 0);
}

pub(crate) async fn team_public_name_before_internal_name(db: &Database) {
    let world = AssignmentWorld::new(db, FakeStore::present("team-name", Some(vec![])));
    let row = add_team_model_to_db(
        &deployment("name-1", "public-name", Some("team-name")),
        &world.writer(),
        &world.teams(None),
    )
    .await
    .expect("the row is created")
    .expect("a team deployment returns its row");
    assert!(row.model_name.starts_with("model_name_team-name_"));
    assert_eq!(
        row.model_info.get("team_public_model_name"),
        Some(&text("public-name"))
    );
    assert_eq!(db.count("name-1").await, 1);
    assert_eq!(
        world.store.appended(),
        vec![vec![String::from("public-name")]]
    );
}

pub(crate) async fn empty_public_name_no_grant(db: &Database) {
    let world = AssignmentWorld::new(db, FakeStore::present("team-empty", Some(vec![])));
    let row = add_team_model_to_db(
        &deployment("empty-1", "", Some("team-empty")),
        &world.writer(),
        &world.teams(None),
    )
    .await
    .expect("the row is created")
    .expect("a team deployment returns its row");
    assert!(row.model_name.starts_with("model_name_team-empty_"));
    assert!(!row.model_info.contains_key("team_public_model_name"));
    assert!(world.store.appended().is_empty());
    assert_eq!(world.store.models(), Some(vec![]));
    assert_eq!(stored_row(db, "empty-1").await.model_name, row.model_name);
    assert_eq!(db.count("empty-1").await, 1);
}

// One team update: where the row starts, which team it moves to, and what the patch should leave behind.
#[derive(Clone, Copy)]
struct MoveOrKeepCase {
    id: &'static str,
    seeded_team: &'static str,
    public_name: &'static str,
    target_team: &'static str,
    target_grants: &'static [&'static str],
    expected_name: &'static str,
    exact: bool,
    expected_grant: Option<&'static str>,
    moved_team: Option<&'static str>,
}

const MOVE_CASE: MoveOrKeepCase = MoveOrKeepCase {
    id: "move-1",
    seeded_team: "team-from",
    public_name: "public-move",
    target_team: "team-to",
    target_grants: &[],
    expected_name: "model_name_team-to_",
    exact: false,
    expected_grant: Some("public-move"),
    moved_team: Some("team-to"),
};

const SAME_TEAM_CASE: MoveOrKeepCase = MoveOrKeepCase {
    id: "same-1",
    seeded_team: "team-same",
    public_name: "public-same",
    target_team: "team-same",
    target_grants: &["public-same"],
    expected_name: "model_name_team-same_same-1",
    exact: true,
    expected_grant: None,
    moved_team: None,
};

async fn apply_team_move_case(db: &Database, case: MoveOrKeepCase) {
    seed(db, case.id, case.seeded_team, Some(case.public_name)).await;
    let before = stored_row(db, case.id).await;
    let grants: Vec<String> = case
        .target_grants
        .iter()
        .map(|value| String::from(*value))
        .collect();
    let world = UpdateWorld::new(
        db,
        FakeStore::present(case.target_team, Some(grants)),
        case.target_team,
    );
    let patch = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: Some(object(vec![("team_id", text(case.target_team))])),
        blocked: None,
    };
    let updated = world
        .update(&before, &patch, None)
        .await
        .expect("the patch updates the row");
    if case.exact {
        assert_eq!(updated.model_name, case.expected_name);
    } else {
        assert!(updated.model_name.starts_with(case.expected_name));
    }
    assert_eq!(
        db.field("model_name", case.id).await.as_deref(),
        Some(updated.model_name.as_str())
    );
    let expected: Vec<Vec<String>> = case
        .expected_grant
        .map_or_else(Vec::new, |name| vec![vec![name.to_owned()]]);
    assert_eq!(world.assignment.store.appended(), expected);
    if let Some(team_id) = case.moved_team {
        assert_eq!(
            stored_row(db, case.id).await.model_info.get("team_id"),
            Some(&text(team_id)),
            "the row moves to the new team"
        );
    }
}

// A move rewrites the internal name and registers the public one there.
pub(crate) async fn team_move_new_internal_name(db: &Database) {
    apply_team_move_case(db, MOVE_CASE).await;
}

// An update within the same team keeps the row's internal name and adds no grant.
pub(crate) async fn same_team_keeps_internal_name(db: &Database) {
    apply_team_move_case(db, SAME_TEAM_CASE).await;
}

pub(crate) async fn sibling_db_grant_retained(db: &Database) {
    seed(db, "sibling-1", "team-sibling", Some("public-sibling")).await;
    let db_model = stored_row(db, "sibling-1").await;
    let store = FakeStore::present("team-sibling", Some(vec![String::from("public-sibling")]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let deployments = FakeDeployments::of(vec![deployment_row(
        "model_name_team-sibling_other",
        object(vec![
            ("team_id", text("team-sibling")),
            ("team_public_model_name", text("public-sibling")),
        ]),
    )]);
    let assignment = TeamAssignment {
        store: Some(&store),
        deployments: Some(&deployments),
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    update_existing_assignment("team-sibling", "renamed", &db_model, &assignment)
        .await
        .expect("the grant is kept");
    assert_eq!(
        store.models(),
        Some(vec![
            String::from("public-sibling"),
            String::from("renamed")
        ])
    );
}

// One existing-team grant update: the row it starts from and the grant it should leave behind.
#[derive(Clone, Copy)]
struct RenameCase {
    id: &'static str,
    team_id: &'static str,
    seeded_public: Option<&'static str>,
    new_name: &'static str,
    grants: &'static [&'static str],
    expected_grant: Option<&'static str>,
}

const FIRST_NAME_CASE: RenameCase = RenameCase {
    id: "first-1",
    team_id: "team-first",
    seeded_public: None,
    new_name: "public-first",
    grants: &[],
    expected_grant: Some("public-first"),
};

const UNCHANGED_NAME_CASE: RenameCase = RenameCase {
    id: "unchanged-1",
    team_id: "team-unchanged",
    seeded_public: Some("public-unchanged"),
    new_name: "public-unchanged",
    grants: &["public-unchanged"],
    expected_grant: None,
};

async fn apply_existing_rename_case(db: &Database, case: RenameCase) {
    seed(db, case.id, case.team_id, case.seeded_public).await;
    let before = stored_row(db, case.id).await;
    let grants: Vec<String> = case
        .grants
        .iter()
        .map(|value| String::from(*value))
        .collect();
    let world = AssignmentWorld::new(db, FakeStore::present(case.team_id, Some(grants)));
    update_existing_assignment(case.team_id, case.new_name, &before, &world.teams(None))
        .await
        .expect("the grant update succeeds");
    let expected: Vec<Vec<String>> = case
        .expected_grant
        .map_or_else(Vec::new, |name| vec![vec![name.to_owned()]]);
    assert_eq!(world.store.appended(), expected);
    let stored = stored_row(db, case.id).await;
    assert_eq!(stored.model_info.get("team_id"), Some(&text(case.team_id)));
    assert_eq!(
        stored.model_info.get("team_public_model_name"),
        case.seeded_public.map(text).as_ref(),
        "the stored public name is untouched"
    );
}

// A row without a stored public name gains the update's name as a grant.
pub(crate) async fn first_public_name_add(db: &Database) {
    apply_existing_rename_case(db, FIRST_NAME_CASE).await;
}

// An update that repeats the stored public name keeps the row and adds no grant.
pub(crate) async fn unchanged_name_no_op(db: &Database) {
    apply_existing_rename_case(db, UNCHANGED_NAME_CASE).await;
}

// Deployment.__init__ mirrors each price in litellm_params onto model_info, and a null price stays unmirrored.
pub(crate) async fn mirror_pricing_on_read(db: &Database) {
    db.insert(
        "mirror-1",
        "mirror-name",
        &object(vec![
            ("model", text("m")),
            ("input_cost_per_token", number(5)),
            ("output_cost_per_token", Json::Null),
        ]),
        &object(vec![]),
    )
    .await;
    let stored = stored_row(db, "mirror-1").await;
    assert_eq!(
        stored.model_info.get("input_cost_per_token"),
        Some(&number(5))
    );
    assert!(!stored.model_info.contains_key("output_cost_per_token"));
}

pub(crate) async fn multi_team_delete_ids(db: &Database) {
    seed_multi_team_rows(db).await;
    let deleted = delete_two_teams(db).await;
    assert_eq!(deleted, vec![String::from("del-1"), String::from("del-2")]);
    assert_deleted_rows(db).await;
    assert_untouched_rows(db).await;
}

async fn seed_multi_team_rows(db: &Database) {
    seed(db, "del-1", "team-m1", Some("public-m1")).await;
    db.insert(
        "del-foreign",
        "model_name_team-m1_foreign",
        &object(vec![("model", text("m"))]),
        &object(vec![("team_id", text("team-other"))]),
    )
    .await;
    seed(db, "del-2", "team-m2", Some("public-m2")).await;
    seed(db, "del-3", "team-m3", Some("public-m3")).await;
}

async fn delete_two_teams(db: &Database) -> Vec<String> {
    let deletion = db.deletion();
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: None,
    };
    let deleted = delete_team_models(
        &[String::from("team-m1"), String::from("team-m2")],
        &mut effects,
    )
    .await
    .expect("the rows delete");
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
    let recorded = removals.lock().expect("the removals open");
    assert_eq!(recorded[0], set(&["del-1", "del-2"]));
    deleted
}

async fn assert_deleted_rows(db: &Database) {
    assert_eq!(db.count("del-1").await, 0);
    assert_eq!(db.count("del-2").await, 0);
}

async fn assert_untouched_rows(db: &Database) {
    assert_eq!(db.count("del-foreign").await, 1);
    assert_eq!(db.count("del-3").await, 1);
}

// The three add-path failures: which side fails and what each leaves behind.
#[derive(Clone, Copy)]
enum AddFailure {
    Cipher,
    RowWrite,
    Grant,
}

fn assert_encryption_error(error: ModelTeamAssignmentError) {
    // the record carries model before any other string param, so the failing cipher names it
    assert!(matches!(
        error,
        ModelTeamAssignmentError::Secrets(ModelSecretsError::Encryption { key, .. })
            if key == "model"
    ));
}

fn assert_table_error(error: &ModelTeamAssignmentError) {
    assert!(matches!(error, ModelTeamAssignmentError::Table(_)));
}

fn assert_team_models_error(error: &ModelTeamAssignmentError) {
    assert!(matches!(error, ModelTeamAssignmentError::TeamModels(_)));
}

async fn assert_row_count(db: &Database, id: &str, expected: i64) {
    assert_eq!(db.count(id).await, expected);
}

async fn assert_stored_name(db: &Database, id: &str, name: &str) {
    assert_eq!(stored_row(db, id).await.model_name, name);
}

async fn assert_stored_public_name(db: &Database, id: &str, name: &str) {
    assert_eq!(
        stored_row(db, id)
            .await
            .model_info
            .get("team_public_model_name"),
        Some(&text(name))
    );
}

fn assert_no_grants(world: &AssignmentWorld<'_>) {
    assert!(world.store.appended().is_empty());
}

async fn apply_add_failure_case(db: &Database, failure: AddFailure) {
    match failure {
        AddFailure::Cipher => {
            let table = db.table();
            let cipher = failing_cipher();
            let writer = ModelWriter {
                table: &table,
                slot: None,
                cipher: &cipher,
                new_master_key: None,
                actor: None,
            };
            let error = add_model_to_db(&deployment("cipher-fail", "gpt-4o", None), &writer)
                .await
                .expect_err("the secret cannot be sealed");
            assert_encryption_error(error);
            assert_row_count(db, "cipher-fail", 0).await;
        }
        AddFailure::RowWrite => {
            db.insert(
                "dup-1",
                "existing-name",
                &object(vec![("model", text("m"))]),
                &object(vec![("id", text("dup-1"))]),
            )
            .await;
            let world = AssignmentWorld::new(db, FakeStore::present("team-write", Some(vec![])));
            let error = add_team_model_to_db(
                &deployment("dup-1", "public-dup", Some("team-write")),
                &world.writer(),
                &world.teams(None),
            )
            .await
            .expect_err("the duplicate row cannot be created");
            assert_table_error(&error);
            assert_stored_name(db, "dup-1", "existing-name").await;
            assert_no_grants(&world);
            assert_row_count(db, "dup-1", 1).await;
        }
        AddFailure::Grant => {
            let world = AssignmentWorld::new(db, FakeStore::absent("team-grant"));
            let error = add_team_model_to_db(
                &deployment("grant-1", "public-grant", Some("team-grant")),
                &world.writer(),
                &world.teams(None),
            )
            .await
            .expect_err("the grant cannot be written");
            assert_team_models_error(&error);
            // the append merges into a team row that does not exist, and the write that follows it fails
            assert_eq!(
                world.store.appended(),
                vec![vec![String::from("public-grant")]]
            );
            assert_stored_public_name(db, "grant-1", "public-grant").await;
            assert_row_count(db, "grant-1", 1).await;
        }
    }
}

// A sealing failure aborts before the insert.
pub(crate) async fn cipher_failure_no_write(db: &Database) {
    apply_add_failure_case(db, AddFailure::Cipher).await;
}

// A duplicate row write fails and writes no grant.
pub(crate) async fn write_failure_no_grant(db: &Database) {
    apply_add_failure_case(db, AddFailure::RowWrite).await;
}

// A failed grant append leaves the row it already wrote.
pub(crate) async fn grant_failure_keeps_row(db: &Database) {
    apply_add_failure_case(db, AddFailure::Grant).await;
}

pub(crate) async fn add_before_delete_failure(db: &Database) {
    seed(db, "order-1", "team-order", Some("public-order")).await;
    let db_model = stored_row(db, "order-1").await;
    let world = UpdateWorld::new(
        db,
        FakeStore::failing_second_write("team-order", Some(vec![String::from("public-order")])),
        "team-order",
    );
    let patch = UpdateDeployment {
        model_name: Some(String::from("claimed")),
        litellm_params: None,
        model_info: Some(object(vec![("team_id", text("team-order"))])),
        blocked: None,
    };
    let deployments = FakeDeployments::of(vec![]);
    world
        .update(&db_model, &patch, Some(&deployments))
        .await
        .expect_err("the delete fails after the add");
    assert_eq!(db.count("order-1").await, 1);
    assert_eq!(
        world.assignment.store.models(),
        Some(vec![String::from("public-order"), String::from("claimed")])
    );
}

pub(crate) async fn missing_db_warn_skip_rename() {
    let db_model = StoredDeployment {
        model_id: String::from("missing-db"),
        model_name: String::from("model_name_team-missing_missing-db"),
        litellm_params: object(vec![("model", text("m"))]),
        model_info: object(vec![
            ("team_id", text("team-missing")),
            ("team_public_model_name", text("public-missing")),
        ]),
        blocked: false,
    };
    let store = FakeStore::present("team-missing", Some(vec![String::from("public-missing")]));
    let cache = FakeCache::default();
    let team_access = access();
    let caller = proxy_admin();
    let assignment = TeamAssignment {
        store: Some(&store),
        deployments: None,
        access: Some(&team_access),
        cache: &cache,
        caller: &caller,
    };
    update_existing_assignment("team-missing", "renamed", &db_model, &assignment)
        .await
        .expect("the missing handle warns and skips");
    assert!(store.appended().is_empty());
    assert_eq!(store.models(), Some(vec![String::from("public-missing")]));
}

pub(crate) async fn delete_transaction_rollback(db: &Database) {
    seed(db, "rollback-1", "team-r1", Some("public-r1")).await;
    seed(db, "rollback-locked", "team-r2", Some("public-r2")).await;
    db.execute(
        "CREATE OR REPLACE FUNCTION b836_refuse_delete() RETURNS trigger AS $$ \
         BEGIN IF OLD.model_id = 'rollback-locked' THEN \
         RAISE EXCEPTION 'locked row'; END IF; RETURN OLD; END; $$ LANGUAGE plpgsql",
    )
    .await;
    db.execute(
        "CREATE TRIGGER b836_refuse_delete BEFORE DELETE ON \"LiteLLM_ProxyModelTable\" \
         FOR EACH ROW EXECUTE FUNCTION b836_refuse_delete()",
    )
    .await;
    let deletion = db.deletion();
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: None,
    };
    delete_team_models(
        &[String::from("team-r1"), String::from("team-r2")],
        &mut effects,
    )
    .await
    .expect_err("the locked row rolls the transaction back");
    assert_eq!(db.count("rollback-1").await, 1);
    assert_eq!(db.count("rollback-locked").await, 1);
    assert!(publisher.published().is_empty());
    assert!(removals.lock().expect("the removals open").is_empty());
}

pub(crate) async fn publish_failure_after_commit(db: &Database) {
    seed(
        db,
        "published-1",
        "team-published",
        Some("public-published"),
    )
    .await;
    let deletion = db.deletion();
    let publisher = FakePublisher::failing();
    let lock = ModelReconcileLock::default();
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: None,
    };
    delete_team_models(&[String::from("team-published")], &mut effects)
        .await
        .expect_err("the publish fails");
    assert_eq!(db.count("published-1").await, 0);
    assert!(removals.lock().expect("the removals open").is_empty());
}

pub(crate) async fn reconcile_lock_before_router_removal(db: &Database) {
    seed(db, "locked-1", "team-locked", Some("public-locked")).await;
    let deletion = db.deletion();
    let publisher = FakePublisher::default();
    let lock = ModelReconcileLock::default();
    let held = lock.clone();
    let guard = held.lock().await;
    let mut catalog = FakeCatalog::default();
    let removals = catalog.shared();
    let mut router = FakeRouter::default();
    let seen = router.shared();
    let mut effects = DeleteEffects {
        deletion: &deletion,
        publisher: &publisher,
        lock: &lock,
        catalog: &mut catalog,
        router: Some(&mut router),
    };
    let team_ids = [String::from("team-locked")];
    let mut future = Box::pin(delete_team_models(&team_ids, &mut effects));
    assert!(
        timeout(Duration::from_millis(100), &mut future)
            .await
            .is_err(),
        "the delete waits for the reconcile lock"
    );
    assert_eq!(db.count("locked-1").await, 0);
    assert_eq!(publisher.published(), vec![CONFIG_OBJECT_TYPE.to_owned()]);
    assert!(removals.lock().expect("the removals open").is_empty());
    assert!(seen.lock().expect("the deletions open").is_empty());
    drop(guard);
    let deleted = future.await.expect("the delete finishes");
    assert_eq!(deleted, vec![String::from("locked-1")]);
    assert_eq!(
        *seen.lock().expect("the deletions open"),
        vec![String::from("locked-1")]
    );
    assert_eq!(
        removals.lock().expect("the removals open")[0],
        set(&["locked-1"])
    );
}
