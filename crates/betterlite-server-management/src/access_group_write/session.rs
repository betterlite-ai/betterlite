use std::future::Future;

use deadpool_postgres::GenericClient;

use crate::access_group_read::error::AccessGroupReadError;
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{
    AccessGroupChanges, AccessGroupRecord, KeyRecord, NewAccessGroup, TeamRecord,
};
use crate::access_group_read::protocols::tables::{
    AccessGroupTable as _, AgentTable as _, KeyTable as _, TeamTable as _, TeamWhere,
};
use crate::access_group_read::teams::require_teams_exist as require_known_teams;

use super::effects::TransactionEffects;
use super::error::AccessGroupWriteError;

// Everything one write transaction reads and writes, so the Postgres adapter and the fixtures run the same pipeline
pub trait WriteSession: Send + Sync {
    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupWriteError>> + Send;

    fn find_by_name(
        &self,
        access_group_name: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupWriteError>> + Send;

    fn require_teams_exist(
        &self,
        team_ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupWriteError>> + Send;

    fn find_keys_carrying(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<KeyRecord>, AccessGroupWriteError>> + Send;

    fn create_group(
        &self,
        new: &NewAccessGroup,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send;

    fn update_group(
        &self,
        access_group_id: &str,
        changes: &AccessGroupChanges,
    ) -> impl Future<Output = Result<AccessGroupRecord, AccessGroupWriteError>> + Send;

    fn delete_group(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn set_team_groups(
        &self,
        team_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn set_key_groups(
        &self,
        token: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn add_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn remove_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn add_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn remove_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn detach_agents(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, AccessGroupWriteError>> + Send;
}

// The real transaction view: B821's table traits for rows and B2340's effects for the assignment loops
pub struct PgSession<'tx, 'deps, C, E> {
    pub tables: &'tx PgAccessGroupTables<'tx, C>,
    pub effects: &'deps E,
}

impl<C: GenericClient + Sync, E: TransactionEffects + ?Sized> WriteSession
    for PgSession<'_, '_, C, E>
{
    async fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> Result<Option<AccessGroupRecord>, AccessGroupWriteError> {
        self.tables
            .find_by_id(access_group_id)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn find_by_name(
        &self,
        access_group_name: &str,
    ) -> Result<Option<AccessGroupRecord>, AccessGroupWriteError> {
        self.tables
            .find_by_name(access_group_name)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn require_teams_exist(&self, team_ids: &[String]) -> Result<(), AccessGroupWriteError> {
        match require_known_teams(self.tables, team_ids).await {
            Ok(()) => Ok(()),
            Err(AccessGroupReadError::UnknownTeams { team_ids }) => {
                Err(AccessGroupWriteError::UnknownTeams { team_ids })
            }
            Err(AccessGroupReadError::Store(error)) => Err(AccessGroupWriteError::Store(error)),
            Err(
                error @ (AccessGroupReadError::NotFound { .. }
                | AccessGroupReadError::NotAllowed
                | AccessGroupReadError::DatabaseNotConnected
                | AccessGroupReadError::InvalidStoredRow { .. }
                | AccessGroupReadError::Names(_)
                | AccessGroupReadError::Cache(_)
                | AccessGroupReadError::MissingResponse),
            ) => Err(AccessGroupWriteError::internal(error.to_string())),
        }
    }

    async fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> Result<Vec<TeamRecord>, AccessGroupWriteError> {
        self.tables
            .find_many(filter)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn find_keys_carrying(
        &self,
        access_group_id: &str,
    ) -> Result<Vec<KeyRecord>, AccessGroupWriteError> {
        self.tables
            .find_carrying(access_group_id)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn create_group(
        &self,
        new: &NewAccessGroup,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        self.tables
            .create(new)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn update_group(
        &self,
        access_group_id: &str,
        changes: &AccessGroupChanges,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        self.tables
            .update(access_group_id, changes)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn delete_group(&self, access_group_id: &str) -> Result<(), AccessGroupWriteError> {
        self.tables
            .delete(access_group_id)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn set_team_groups(
        &self,
        team_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.tables
            .set_access_group_ids(team_id, ids)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn set_key_groups(
        &self,
        token: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.tables
            .set_access_group_ids(token, ids)
            .await
            .map_err(AccessGroupWriteError::from)
    }

    async fn add_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .add_teams(self.tables, ids, access_group_id)
            .await
    }

    async fn remove_teams(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .remove_teams(self.tables, ids, access_group_id)
            .await
    }

    async fn add_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .add_keys(self.tables, ids, access_group_id)
            .await
    }

    async fn remove_keys(
        &self,
        access_group_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .remove_keys(self.tables, ids, access_group_id)
            .await
    }

    async fn detach_agents(
        &self,
        access_group_id: &str,
    ) -> Result<Vec<String>, AccessGroupWriteError> {
        self.effects
            .detach_agents(self.tables, access_group_id)
            .await
    }
}
