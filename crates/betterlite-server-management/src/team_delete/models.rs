use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::redis_cache::RedisCache;

use super::error::TeamDeleteError;
use super::ports::TeamModelDeletion;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_team_assignment::delete::delete_team_models as delete_models_for_teams;
use crate::model_team_assignment::store::{PostgresTeamDeletion, RedisConfigChangePublisher};
use crate::model_team_assignment::types::{AutoRouterCatalog, DeleteEffects};

// the server keeps no local model catalog yet, so B836's catalog eviction has nothing to remove here
struct NoCatalog;

impl AutoRouterCatalog for NoCatalog {
    fn remove_catalog_entries(&mut self, _model_ids: &BTreeSet<String>) {}
}

pub struct PostgresModelDeletion<'deps> {
    pub store: &'deps PostgresStore,
    pub cache: Option<&'deps RedisCache>,
    pub lock: &'deps ModelReconcileLock,
}

#[async_trait]
impl TeamModelDeletion for PostgresModelDeletion<'_> {
    async fn delete_team_models(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let availability = Availability::default();
        let client = PrismaClient {
            writer: self.store,
            reader: self.store,
            availability: &availability,
        };
        let deletion = PostgresTeamDeletion {
            client: Some(client),
        };
        let publisher = RedisConfigChangePublisher { cache: self.cache };
        let mut catalog = NoCatalog;
        let mut effects = DeleteEffects {
            deletion: &deletion,
            publisher: &publisher,
            lock: self.lock,
            catalog: &mut catalog,
            router: None,
        };
        delete_models_for_teams(team_ids, &mut effects)
            .await
            .map_err(TeamDeleteError::from)?;
        Ok(())
    }
}
