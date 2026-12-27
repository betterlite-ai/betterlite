use super::error::TeamDeleteError;
use super::ports::TeamModelDeletion;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_team_assignment::delete::delete_team_models as delete_models_for_teams;
use crate::model_team_assignment::store::{PostgresTeamDeletion, RedisConfigChangePublisher};
use crate::model_team_assignment::types::{DeleteEffects, ModelEviction};
use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::redis_cache::RedisCache;
// prisma_client.db: the team model reads take the replica while it is available, the deletes take the writer
pub struct PostgresModelDeletion<'deps> {
    pub stores: &'deps RoutedStores,
    pub cache: Option<&'deps RedisCache>,
    pub lock: &'deps ModelReconcileLock,
    pub eviction: &'deps dyn ModelEviction,
}
#[async_trait]
impl TeamModelDeletion for PostgresModelDeletion<'_> {
    async fn delete_team_models(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let deletion = PostgresTeamDeletion {
            client: Some(self.stores.client()),
        };
        let publisher = RedisConfigChangePublisher { cache: self.cache };
        let effects = DeleteEffects {
            deletion: &deletion,
            publisher: &publisher,
            lock: self.lock,
            eviction: self.eviction,
        };
        delete_models_for_teams(team_ids, &effects)
            .await
            .map_err(TeamDeleteError::from)?;
        Ok(())
    }
}
