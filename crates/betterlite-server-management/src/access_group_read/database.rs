use std::future::Future;
use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;

use super::protocols::error::AccessGroupStoreError;
use super::protocols::postgres::PgAccessGroupTables;
use super::protocols::records::{AccessGroupRecord, TeamRecord};
use super::protocols::tables::{AccessGroupTable as _, TeamTable as _, TeamWhere};

// The two reads a GET makes, each opening one pooled session so a request never pins a connection
pub trait AccessGroupReadDatabase: Send + Sync {
    fn list_newest_first(
        &self,
    ) -> impl Future<Output = Result<Vec<AccessGroupRecord>, AccessGroupStoreError>> + Send;

    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupStoreError>> + Send;

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupStoreError>> + Send;
}

pub struct PostgresAccessGroupRead {
    pub store: Arc<PostgresStore>,
}

impl AccessGroupReadDatabase for PostgresAccessGroupRead {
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
