#![cfg(test)]
#![allow(
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "each scenario states one LiteLLM behavior end to end against a real database"
)]

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::model_block::reload::WriteReload;
use crate::model_team_assignment::store::PostgresModelTable;
use crate::model_team_assignment::types::{ModelWriter, StoredDeployment, TeamAssignment};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::team_models::store::PostgresTeamModels;

use super::super::checks::NoMemberRouter;
use super::super::error::CreateFailure;
use super::super::request::decode;
use super::super::service::{Dependencies, create_stored_model};
use super::support::{
    FakeAlerts, FakeCache, FakeChecks, FakeReload, FakeTeamRows, Flag, access, cipher,
    failing_cipher, opened, proxy_admin,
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
        let url = Environment::parse_from(["b1215-model-create-tests"])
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

    async fn team_models(&self, team_id: &str) -> Option<Vec<String>> {
        let client = self.pool.get().await.expect("the database connection");
        client
            .query_opt(
                "SELECT models FROM \"LiteLLM_TeamTable\" WHERE team_id = $1",
                &[&team_id],
            )
            .await
            .expect("the team read runs")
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

struct World<'db> {
    db: &'db Database,
    team_rows: FakeTeamRows,
    team_access: TeamAccess,
    cache: FakeCache,
    cipher: DbCipher,
    caller: TeamCaller,
}

impl<'db> World<'db> {
    fn new(db: &'db Database, team_id: &str) -> Self {
        Self {
            db,
            team_rows: FakeTeamRows::with_team(team_id),
            team_access: access(),
            cache: FakeCache::default(),
            cipher: cipher(),
            caller: proxy_admin(),
        }
    }

    fn failing_cipher(db: &'db Database, team_id: &str) -> Self {
        Self {
            cipher: failing_cipher(),
            ..Self::new(db, team_id)
        }
    }

    async fn create(
        &self,
        body: &str,
        reload: &mut dyn WriteReload,
    ) -> Result<StoredDeployment, CreateFailure> {
        let request = decode(body.as_bytes()).expect("the request decodes");
        let table = self.db.table();
        let teams_store = self.db.teams();
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: &self.team_access,
        };
        let teams = TeamAssignment {
            store: Some(&teams_store),
            deployments: None,
            access: Some(&self.team_access),
            cache: &self.cache,
            caller: &self.caller,
        };
        let alerts = FakeAlerts::default();
        let attribution = Flag { enabled: true };
        let checks = FakeChecks::default();
        let writer = ModelWriter {
            table: &table,
            slot: None,
            cipher: &self.cipher,
            new_master_key: None,
            actor: self.caller.user_id.as_deref(),
        };
        let dependencies = Dependencies {
            writer: Some(writer),
            store_model_in_db: true,
            access: &write_access,
            member_router: None::<&NoMemberRouter>,
            teams,
            checks: &checks,
            attribution: &attribution,
            catalog: None,
            environment: None,
            alerting: &[],
            alerts: &alerts,
        };
        create_stored_model(&request, &self.caller, &dependencies, reload).await
    }
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn object(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

fn body(model_name: &str, id: &str, team_id: Option<&str>) -> String {
    let mut info = vec![("id", text(id))];
    if let Some(team) = team_id {
        info.push(("team_id", text(team)));
    }
    let info_json = serde_json::to_string(&Json::Object(object(info))).expect("the info encodes");
    let params = serde_json::to_string(&Json::Object(object(vec![
        ("model", text("openai/gpt-4o")),
        ("api_key", text("sk-secret")),
    ])))
    .expect("the params encode");
    format!(r#"{{"model_name":"{model_name}","litellm_params":{params},"model_info":{info_json}}}"#)
}

async fn pinned_stored_row() {
    let db = Database::new().await;
    let world = World::new(&db, "team-db");
    let mut reload = FakeReload::live(&["m-db-1"]);
    let row = world
        .create(&body("db-model", "m-db-1", None), &mut reload)
        .await
        .expect("the row is stored");
    assert_eq!(row.model_id, "m-db-1");
    assert_eq!(db.count("m-db-1").await, 1);
    let stored = db
        .field("litellm_params", "m-db-1")
        .await
        .expect("the params are stored");
    let sealed: JsonObject = serde_json::from_str(&stored).expect("the params decode");
    let model = match sealed.get("model") {
        Some(Json::Text(value)) => value.clone(),
        other => panic!("model is sealed text, not {other:?}"),
    };
    let api_key = match sealed.get("api_key") {
        Some(Json::Text(value)) => value.clone(),
        other => panic!("api_key is sealed text, not {other:?}"),
    };
    assert_ne!(model, "openai/gpt-4o");
    assert_eq!(opened(&model).as_deref(), Some("openai/gpt-4o"));
    assert_eq!(opened(&api_key).as_deref(), Some("sk-secret"));
    let info = db
        .field("model_info", "m-db-1")
        .await
        .expect("the info is stored");
    let parsed: JsonObject = serde_json::from_str(&info).expect("the info decodes");
    assert_eq!(parsed.get("id"), Some(&text("m-db-1")));
    assert_eq!(
        db.field("created_by", "m-db-1").await.as_deref(),
        Some("admin-user")
    );
    assert_eq!(
        db.field("updated_by", "m-db-1").await.as_deref(),
        Some("admin-user")
    );
    assert_eq!(
        db.field("model_name", "m-db-1").await.as_deref(),
        Some("db-model")
    );
    db.teardown().await;
}

async fn pinned_team_grant() {
    let db = Database::new().await;
    db.execute("INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ('team-db')")
        .await;
    let world = World::new(&db, "team-db");
    let mut reload = FakeReload::live(&["m-db-team"]);
    world
        .create(
            &body("public-db-name", "m-db-team", Some("team-db")),
            &mut reload,
        )
        .await
        .expect("the team deployment is stored");
    assert_eq!(db.count("m-db-team").await, 1);
    let name = db
        .field("model_name", "m-db-team")
        .await
        .expect("the internal name is stored");
    assert!(name.starts_with("model_name_team-db_"), "{name}");
    let info = db
        .field("model_info", "m-db-team")
        .await
        .expect("the info is stored");
    let parsed: JsonObject = serde_json::from_str(&info).expect("the info decodes");
    assert_eq!(
        parsed.get("team_public_model_name"),
        Some(&text("public-db-name"))
    );
    assert_eq!(
        db.team_models("team-db").await,
        Some(vec![
            String::from("all-proxy-models"),
            String::from("public-db-name")
        ])
    );
    db.teardown().await;
}

async fn failure_cipher_writes_no_row() {
    let db = Database::new().await;
    db.execute("INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ('team-db')")
        .await;
    let world = World::failing_cipher(&db, "team-db");
    let mut reload = FakeReload::live(&["m-sealed"]);
    world
        .create(
            &body("public-db-name", "m-sealed", Some("team-db")),
            &mut reload,
        )
        .await
        .expect_err("the secret cannot be sealed");
    assert_eq!(db.count("m-sealed").await, 0);
    let prefix = "model_name_team-db_";
    let client = db.pool.get().await.expect("the database connection");
    let prefix_rows: i64 = client
        .query_one(
            "SELECT count(*) FROM \"LiteLLM_ProxyModelTable\" WHERE starts_with(model_name, $1)",
            &[&prefix],
        )
        .await
        .expect("the prefix count runs")
        .get(0);
    assert_eq!(prefix_rows, 0);
    assert_eq!(db.team_models("team-db").await, None);
    db.teardown().await;
}

async fn failure_write_leaves_no_grant() {
    let db = Database::new().await;
    db.execute("INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ('team-db')")
        .await;
    db.insert(
        "m-dup",
        "seeded-row",
        &object(vec![("model", text("openai/gpt-4o"))]),
        &object(vec![("id", text("m-dup"))]),
    )
    .await;
    let world = World::new(&db, "team-db");
    let mut reload = FakeReload::live(&["m-dup"]);
    world
        .create(
            &body("public-db-name", "m-dup", Some("team-db")),
            &mut reload,
        )
        .await
        .expect_err("the row already exists");
    assert_eq!(db.count("m-dup").await, 1);
    assert_eq!(
        db.field("model_name", "m-dup").await.as_deref(),
        Some("seeded-row")
    );
    let prefix = "model_name_team-db_";
    let client = db.pool.get().await.expect("the database connection");
    let prefix_rows: i64 = client
        .query_one(
            "SELECT count(*) FROM \"LiteLLM_ProxyModelTable\" WHERE starts_with(model_name, $1)",
            &[&prefix],
        )
        .await
        .expect("the prefix count runs")
        .get(0);
    assert_eq!(prefix_rows, 0);
    assert_eq!(db.team_models("team-db").await, None);
    db.teardown().await;
}

pub(crate) async fn pinned_rows() {
    pinned_stored_row().await;
    pinned_team_grant().await;
}

pub(crate) async fn failure_effects() {
    failure_cipher_writes_no_row().await;
    failure_write_leaves_no_grant().await;
}
