use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use tokio_util::task::TaskTracker;

// key info's access check only needs the team row; the cache and permission reads stay empty
struct NoCaches;

#[async_trait]
impl TeamCache for NoCaches {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl ObjectPermissionCache for NoCaches {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}

#[async_trait]
impl ObjectPermissionStore for NoCaches {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

// the writer read user_belongs_to_keys_team performs, with no cache in front of it
#[must_use]
pub fn team_lookup(store: &PostgresStore, deadline_seconds: f64, tasks: TaskTracker) -> TeamLookup {
    let availability = Arc::new(Availability::default());
    let tracker = Arc::new(DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    });
    let rows = DatabaseTeamStore {
        reader: store.clone(),
        writer: store.clone(),
        availability,
        default_deadline_seconds: deadline_seconds,
        tracker,
        tasks,
    };
    let caches = Arc::new(NoCaches);
    let cache: Arc<dyn TeamCache> = Arc::<NoCaches>::clone(&caches);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<NoCaches>::clone(&caches);
    let permission_reader: Arc<dyn ObjectPermissionStore> = Arc::<NoCaches>::clone(&caches);
    let permission_writer: Arc<dyn ObjectPermissionStore> = Arc::<NoCaches>::clone(&caches);
    TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store: Arc::new(rows),
            permission_reader,
            permission_writer,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(1_000, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

// the same empty caches with no database behind them, for a caller whose key has no team row to read
#[must_use]
pub fn empty_team_lookup() -> TeamLookup {
    let caches = Arc::new(NoCaches);
    let cache: Arc<dyn TeamCache> = Arc::<NoCaches>::clone(&caches);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<NoCaches>::clone(&caches);
    TeamLookup {
        cache,
        permission_cache,
        database: None,
        provisioner: None,
        cadence: Arc::new(Cadence::new(1_000, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}
