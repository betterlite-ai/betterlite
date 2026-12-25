use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamCache, TeamCacheError, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct Store {
    pub row: Mutex<Option<JsonData>>,
    pub calls: Mutex<Vec<String>>,
}

pub(super) fn lookup(store: &Arc<Store>) -> TeamLookup {
    let cache: Arc<dyn TeamCache> = Arc::<Store>::clone(store);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<Store>::clone(store);
    let reader: Arc<dyn ObjectPermissionStore> = Arc::<Store>::clone(store);
    let rows: Arc<dyn TeamStore> = Arc::<Store>::clone(store);
    TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store: rows,
            permission_reader: Arc::clone(&reader),
            permission_writer: reader,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 60,
    }
}
#[async_trait]
impl TeamCache for Store {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        self.calls.lock().unwrap().push("cache".to_owned());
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
        _id: &str,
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
        _id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}
#[async_trait]
impl ObjectPermissionCache for Store {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }
    async fn write(
        &self,
        _key: &str,
        _row: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }
    fn management_ttl(&self) -> f64 {
        60.0_f64
    }
}
#[async_trait]
impl ObjectPermissionStore for Store {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}
#[async_trait]
impl TeamStore for Store {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("team:{team_id}:{use_writer}"));
        Ok(self.row.lock().unwrap().clone())
    }
    async fn find_by_alias(&self, _alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }
    async fn find_access_group(&self, _id: &str, _writer: bool) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}
