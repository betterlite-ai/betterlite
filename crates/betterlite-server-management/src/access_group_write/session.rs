use std::future::Future;

use deadpool_postgres::GenericClient;

use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{
    AccessGroupChanges, AccessGroupRecord, KeyRecord, NewAccessGroup, TeamRecord,
};
use crate::access_group_read::protocols::tables::{
    AccessGroupTable as _, KeyTable as _, TeamTable as _, TeamWhere,
};
use crate::access_group_read::teams::require_teams_exist as require_known_teams;

use super::effects::{MemberTarget, MembershipDirection, TransactionEffects};
use super::error::{AccessGroupWriteError, from_read_error};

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

    fn set_owner_groups(
        &self,
        target: MemberTarget,
        owner: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn change_membership(
        &self,
        target: MemberTarget,
        direction: MembershipDirection,
        access_group_id: &str,
        ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send;

    fn detach_agents(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, AccessGroupWriteError>> + Send;
}

// The real transaction view: B821's table traits for rows and B2340's effects for the assignment work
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
        forward(self.tables.find_by_id(access_group_id)).await
    }

    async fn find_by_name(
        &self,
        access_group_name: &str,
    ) -> Result<Option<AccessGroupRecord>, AccessGroupWriteError> {
        forward(self.tables.find_by_name(access_group_name)).await
    }

    async fn require_teams_exist(&self, team_ids: &[String]) -> Result<(), AccessGroupWriteError> {
        require_known_teams(self.tables, team_ids)
            .await
            .map_err(from_read_error)
    }

    async fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> Result<Vec<TeamRecord>, AccessGroupWriteError> {
        forward(self.tables.find_many(filter)).await
    }

    async fn find_keys_carrying(
        &self,
        access_group_id: &str,
    ) -> Result<Vec<KeyRecord>, AccessGroupWriteError> {
        forward(KeyTable::find_carrying(self.tables, access_group_id)).await
    }

    async fn create_group(
        &self,
        new: &NewAccessGroup,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        forward(self.tables.create(new)).await
    }

    async fn update_group(
        &self,
        access_group_id: &str,
        changes: &AccessGroupChanges,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        forward(self.tables.update(access_group_id, changes)).await
    }

    async fn delete_group(&self, access_group_id: &str) -> Result<(), AccessGroupWriteError> {
        forward(self.tables.delete(access_group_id)).await
    }

    async fn set_owner_groups(
        &self,
        target: MemberTarget,
        owner: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        match target {
            MemberTarget::Team => TeamTable::set_access_group_ids(self.tables, owner, ids).await,
            MemberTarget::Key => KeyTable::set_access_group_ids(self.tables, owner, ids).await,
        }
        .map_err(AccessGroupWriteError::from)
    }

    async fn change_membership(
        &self,
        target: MemberTarget,
        direction: MembershipDirection,
        access_group_id: &str,
        ids: &[String],
    ) -> Result<(), AccessGroupWriteError> {
        self.effects
            .change_membership(self.tables, target, direction, ids, access_group_id)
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

// The owner column and list both membership tables share, so one detach loop serves teams and keys
pub(crate) trait MemberRow {
    const TARGET: MemberTarget;

    fn owner(&self) -> &str;

    fn groups(&self) -> &Option<Vec<String>>;
}

impl MemberRow for TeamRecord {
    const TARGET: MemberTarget = MemberTarget::Team;

    fn owner(&self) -> &str {
        &self.team_id
    }

    fn groups(&self) -> &Option<Vec<String>> {
        &self.access_group_ids
    }
}

impl MemberRow for KeyRecord {
    const TARGET: MemberTarget = MemberTarget::Key;

    fn owner(&self) -> &str {
        &self.token
    }

    fn groups(&self) -> &Option<Vec<String>> {
        &self.access_group_ids
    }
}

pub(crate) fn without_group(groups: Option<&[String]>, access_group_id: &str) -> Vec<String> {
    groups
        .unwrap_or_default()
        .iter()
        .filter(|id| id.as_str() != access_group_id)
        .cloned()
        .collect()
}

// B821's table calls all answer with the store's error, so one adapter serves every forwarding method
async fn forward<T, Operation>(operation: Operation) -> Result<T, AccessGroupWriteError>
where
    Operation: Future<Output = Result<T, AccessGroupStoreError>> + Send,
{
    operation.await.map_err(AccessGroupWriteError::from)
}
