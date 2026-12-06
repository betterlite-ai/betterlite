use std::future::Future;
use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;

use crate::access_group_read::database::AccessGroupReadDatabase;
use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{AccessGroupRecord, TeamRecord};
use crate::access_group_read::protocols::tables::{
    AccessGroupTable as _, TeamTable as _, TeamWhere,
};
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};

use super::effects::{MembershipDirection, PostCommitEffects, TransactionEffects};
use super::error::{AccessGroupWriteError, map_unique_conflict};
use super::pipeline::{self, UpdateOutcome};
use super::session::PgSession;

// The three commands the route handlers call; each implementation owns its own transaction and post-commit order
pub trait AccessGroupWriteDatabase: Send + Sync {
    fn create(
        &self,
        request: &AccessGroupCreateRequest,
        actor: Option<String>,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send;

    fn update(
        &self,
        access_group_id: &str,
        request: &AccessGroupUpdateRequest,
        actor: Option<String>,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send;

    fn delete(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;
}

pub struct PostgresAccessGroupWrite<Effects> {
    pub store: Arc<PostgresStore>,
    pub effects: Effects,
}

impl<Effects> AccessGroupWriteDatabase for PostgresAccessGroupWrite<Effects>
where
    Effects: TransactionEffects + PostCommitEffects,
{
    async fn create(
        &self,
        request: &AccessGroupCreateRequest,
        actor: Option<String>,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        let mut client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        let transaction = client
            .transaction()
            .await
            .map_err(AccessGroupStoreError::from)?;
        let record = {
            let tables = PgAccessGroupTables {
                client: &transaction,
            };
            let session = PgSession {
                tables: &tables,
                effects: &self.effects,
            };
            match pipeline::create(&session, request, actor).await {
                Ok(record) => record,
                Err(error) => {
                    return Err(map_unique_conflict(error, &request.access_group_name));
                }
            }
        };
        transaction
            .commit()
            .await
            .map_err(AccessGroupStoreError::from)?;

        self.effects.cache_group(&record).await?;
        let team_ids = request.assigned_team_ids.clone().unwrap_or_default();
        self.effects
            .patch_team_caches(&team_ids, &record.access_group_id, MembershipDirection::Add)
            .await?;
        let key_ids = request.assigned_key_ids.clone().unwrap_or_default();
        self.effects
            .patch_key_caches(&key_ids, &record.access_group_id, MembershipDirection::Add)
            .await?;
        Ok(record)
    }

    async fn update(
        &self,
        access_group_id: &str,
        request: &AccessGroupUpdateRequest,
        actor: Option<String>,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        let mut client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        let transaction = client
            .transaction()
            .await
            .map_err(AccessGroupStoreError::from)?;
        let outcome = {
            let tables = PgAccessGroupTables {
                client: &transaction,
            };
            let session = PgSession {
                tables: &tables,
                effects: &self.effects,
            };
            match pipeline::update(&session, access_group_id, request, actor).await {
                Ok(outcome) => outcome,
                Err(error) => {
                    let name = request.access_group_name.clone().unwrap_or_default();
                    return Err(map_unique_conflict(error, &name));
                }
            }
        };
        transaction
            .commit()
            .await
            .map_err(AccessGroupStoreError::from)?;

        self.effects.cache_group(&outcome.record).await?;
        self.patch_update_caches(&outcome, access_group_id).await?;
        Ok(outcome.record)
    }

    async fn delete(&self, access_group_id: &str) -> Result<(), AccessGroupWriteError> {
        let mut client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        let transaction = client
            .transaction()
            .await
            .map_err(AccessGroupStoreError::from)?;
        let outcome = {
            let tables = PgAccessGroupTables {
                client: &transaction,
            };
            let session = PgSession {
                tables: &tables,
                effects: &self.effects,
            };
            pipeline::delete(&session, access_group_id).await?
        };
        transaction
            .commit()
            .await
            .map_err(AccessGroupStoreError::from)?;

        self.effects.invalidate_group(access_group_id).await?;
        self.effects
            .detach_registry(&outcome.detached_agent_ids, access_group_id)
            .await?;
        self.effects
            .patch_team_caches(
                &outcome.affected_team_ids,
                access_group_id,
                MembershipDirection::Remove,
            )
            .await?;
        self.effects
            .patch_key_caches(
                &outcome.affected_key_tokens,
                access_group_id,
                MembershipDirection::Remove,
            )
            .await?;
        Ok(())
    }
}

impl<Effects> PostgresAccessGroupWrite<Effects>
where
    Effects: TransactionEffects + PostCommitEffects,
{
    async fn patch_update_caches(
        &self,
        outcome: &UpdateOutcome,
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .patch_team_caches(
                &outcome.teams_to_add,
                access_group_id,
                MembershipDirection::Add,
            )
            .await?;
        self.effects
            .patch_team_caches(
                &outcome.teams_to_remove,
                access_group_id,
                MembershipDirection::Remove,
            )
            .await?;
        self.effects
            .patch_key_caches(
                &outcome.keys_to_add,
                access_group_id,
                MembershipDirection::Add,
            )
            .await?;
        self.effects
            .patch_key_caches(
                &outcome.keys_to_remove,
                access_group_id,
                MembershipDirection::Remove,
            )
            .await?;
        Ok(())
    }
}

impl<Effects> AccessGroupReadDatabase for PostgresAccessGroupWrite<Effects>
where
    Effects: Send + Sync,
{
    async fn list_newest_first(&self) -> Result<Vec<AccessGroupRecord>, AccessGroupStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        PgAccessGroupTables { client: &client }
            .list_newest_first()
            .await
    }

    async fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> Result<Option<AccessGroupRecord>, AccessGroupStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        PgAccessGroupTables { client: &client }
            .find_by_id(access_group_id)
            .await
    }

    async fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> Result<Vec<TeamRecord>, AccessGroupStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(AccessGroupStoreError::Database)?;
        PgAccessGroupTables { client: &client }
            .find_many(filter)
            .await
    }
}
