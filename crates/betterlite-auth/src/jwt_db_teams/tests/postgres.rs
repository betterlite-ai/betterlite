use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::support::{Memberships, Script, membership_lookup};

use crate::auth_prefetch::permission::lookup::ObjectPermissionCache;
use crate::auth_prefetch::permission::store::ObjectPermissionStore;
use crate::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use crate::auth_team_lookup::ports::{TeamCache, TeamProvisioner, TeamSeed, TeamStore};
use crate::auth_team_lookup::store::DatabaseTeamStore;
use crate::auth_user_lookup::cadence::{Cadence, WallClock};
use crate::auth_user_lookup::ports::PortError;
use crate::jwt_db_teams::error::DbTeamsError;
use crate::jwt_db_teams::single::resolve_single_team_fallback;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn provision() -> PostgresFixture {
    let url = Environment::parse_from(["jwt-db-teams-postgres-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap()
}

fn pool_for(fixture: &PostgresFixture) -> Pool {
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    Pool::builder(manager).max_size(4).build().unwrap()
}

fn database_store(reader: PostgresStore, writer: PostgresStore) -> DatabaseTeamStore {
    DatabaseTeamStore {
        reader,
        writer,
        availability: Arc::new(Availability::default()),
        default_deadline_seconds: f64::INFINITY,
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
    }
}

// the upsert write B804 owns in production: one committed INSERT, then the row read back through the writer
struct UpsertProvisioner {
    store: Arc<DatabaseTeamStore>,
}

#[async_trait]
impl TeamProvisioner for UpsertProvisioner {
    async fn create(&self, seed: TeamSeed) -> Result<LiteLLMTeamTable, PortError> {
        let client = self
            .store
            .writer
            .session()
            .await
            .map_err(|error| PortError::new(&error.to_string()))?;
        client
            .execute(
                "INSERT INTO \"LiteLLM_TeamTable\" (team_id) VALUES ($1)",
                &[&seed.team_id],
            )
            .await
            .map_err(|error| PortError::new(&error.to_string()))?;
        let row = self
            .store
            .find_team(&seed.team_id, true)
            .await
            .map_err(|error| PortError::new(&error.to_string()))?
            .ok_or_else(|| PortError::new("the upserted row is absent"))?;
        LiteLLMTeamTableCachedObj::try_from(row)
            .map(|cached| cached.team)
            .map_err(|error| PortError::new(&error.to_string()))
    }
}

fn team_lookup(store: &Arc<DatabaseTeamStore>) -> TeamLookup {
    let script = Arc::new(Script::new());
    let cache: Arc<dyn TeamCache> = Arc::<Script>::clone(&script);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<Script>::clone(&script);
    let permission_reader: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(&script);
    let permission_writer: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(&script);
    let team_store: Arc<dyn TeamStore> = Arc::<DatabaseTeamStore>::clone(store);
    let provisioner: Arc<dyn TeamProvisioner> = Arc::new(UpsertProvisioner {
        store: Arc::clone(store),
    });
    TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store: team_store,
            permission_reader,
            permission_writer,
        }),
        provisioner: Some(provisioner),
        cadence: Arc::new(Cadence::new(1024, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

#[tokio::test]
async fn postgres_upsert_survives_late_failure() {
    let fixture = provision().await;
    let postgres = PostgresStore {
        pool: Some(pool_for(&fixture)),
    };
    let store = Arc::new(database_store(postgres.clone(), postgres.clone()));
    let lookup = team_lookup(&store);
    let members = Memberships::new();
    members.fail_as_outage();
    let memberships = membership_lookup(&members, true);
    let ids = vec!["team-up".to_owned()];
    let error =
        resolve_single_team_fallback(&ids, Some("user-1"), Some(true), &lookup, &memberships)
            .await
            .expect_err("the membership read fails after the upsert committed");
    assert!(matches!(error, DbTeamsError::Membership(_)));
    let row = store
        .find_team("team-up", true)
        .await
        .expect("the team table is readable")
        .expect("the upserted row survives the later failure");
    let cached = LiteLLMTeamTableCachedObj::try_from(row).expect("the upserted row validates");
    assert_eq!(cached.team.fields.base.team_id, "team-up");

    store.tasks.close();
    store.tasks.wait().await;
    if let Some(pool) = postgres.pool.as_ref() {
        pool.close();
    }
    fixture.close_async().await.expect("the fixture closes");
}
