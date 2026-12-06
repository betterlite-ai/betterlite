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

use super::effects::{MemberTarget, MembershipDirection, PostCommitEffects, TransactionEffects};
use super::error::AccessGroupWriteError;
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
        let tables = PgAccessGroupTables {
            client: &transaction,
        };
        let session = PgSession {
            tables: &tables,
            effects: &self.effects,
        };
        let record = pipeline::create(&session, request, actor).await?;
        transaction
            .commit()
            .await
            .map_err(AccessGroupStoreError::from)?;

        self.effects.cache_group(&record).await?;
        let group_id = record.access_group_id.as_str();
        let add = MembershipDirection::Add;
        let team_ids = request.assigned_team_ids.clone().unwrap_or_default();
        let key_ids = request.assigned_key_ids.clone().unwrap_or_default();
        self.effects
            .patch_caches(MemberTarget::Team, &team_ids, group_id, add)
            .await?;
        self.effects
            .patch_caches(MemberTarget::Key, &key_ids, group_id, add)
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
        let tables = PgAccessGroupTables {
            client: &transaction,
        };
        let session = PgSession {
            tables: &tables,
            effects: &self.effects,
        };
        let outcome = pipeline::update(&session, access_group_id, request, actor).await?;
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
        let tables = PgAccessGroupTables {
            client: &transaction,
        };
        let session = PgSession {
            tables: &tables,
            effects: &self.effects,
        };
        let outcome = pipeline::delete(&session, access_group_id).await?;
        transaction
            .commit()
            .await
            .map_err(AccessGroupStoreError::from)?;

        self.effects.invalidate_group(access_group_id).await?;
        self.effects
            .detach_registry(&outcome.detached_agent_ids, access_group_id)
            .await?;
        let remove = MembershipDirection::Remove;
        for (target, ids) in [
            (MemberTarget::Team, &outcome.affected_team_ids),
            (MemberTarget::Key, &outcome.affected_key_tokens),
        ] {
            self.effects
                .patch_caches(target, ids, access_group_id, remove)
                .await?;
        }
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
            .patch_caches(
                MemberTarget::Team,
                &outcome.teams_to_add,
                access_group_id,
                MembershipDirection::Add,
            )
            .await?;
        self.effects
            .patch_caches(
                MemberTarget::Team,
                &outcome.teams_to_remove,
                access_group_id,
                MembershipDirection::Remove,
            )
            .await?;
        self.effects
            .patch_caches(
                MemberTarget::Key,
                &outcome.keys_to_add,
                access_group_id,
                MembershipDirection::Add,
            )
            .await?;
        self.effects
            .patch_caches(
                MemberTarget::Key,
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
