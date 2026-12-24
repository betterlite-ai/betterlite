use super::error::TeamDeleteError;
use super::ports::TeamModelDeletion;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_team_assignment::delete::delete_team_models as delete_models_for_teams;
use crate::model_team_assignment::store::{PostgresTeamDeletion, RedisConfigChangePublisher};
use crate::model_team_assignment::types::{DeleteEffects, ModelEviction};
use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redis::redis_cache::RedisCache;
pub struct PostgresModelDeletion<'deps> {
    pub store: &'deps PostgresStore,
    pub cache: Option<&'deps RedisCache>,
    pub lock: &'deps ModelReconcileLock,
    pub eviction: &'deps dyn ModelEviction,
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
