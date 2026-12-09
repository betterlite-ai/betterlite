use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::RowDecoder as _;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::team_member_bulk::ports::{
    TeamPermissionRow, TeamPermissionTables, TeamPermissionUpdate,
};
use crate::team_member_writes::error::{InternalFailure, MemberWriteError};

const UPDATE_SQL: &str = "UPDATE \"LiteLLM_TeamTable\" SET \"team_member_permissions\" = $2::TEXT[], \"updated_at\" = (NOW() AT TIME ZONE 'UTC') WHERE \"team_id\" = $1 RETURNING row_to_json(\"LiteLLM_TeamTable\")::TEXT";
const BY_IDS_SQL: &str = "SELECT \"team_id\", \"team_member_permissions\" FROM \"LiteLLM_TeamTable\" WHERE \"team_id\" = ANY($1::TEXT[]) ORDER BY \"team_id\" ASC";
const PAGE_SQL: &str = "SELECT \"team_id\", \"team_member_permissions\" FROM \"LiteLLM_TeamTable\" WHERE ($1::TEXT IS NULL OR \"team_id\" > $1) ORDER BY \"team_id\" ASC LIMIT $2";

// The permission column over the gateway's writer store.
pub struct PostgresTeamPermissions {
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl TeamPermissionTables for PostgresTeamPermissions {
    async fn update_permissions(
        &self,
        team_id: &str,
        permissions: &[String],
    ) -> Result<Option<LiteLLMTeamTable>, MemberWriteError> {
        let client = self.store.session().await?;
        let permissions = permissions.to_vec();
        let params: [&(dyn ToSql + Sync); 2] = [&team_id, &permissions];
        let row = client
            .query_opt(UPDATE_SQL, &params)
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        match row.as_ref() {
            None => Ok(None),
            Some(found) => Ok(Some(decode_team(found)?)),
        }
    }

    async fn by_ids(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<TeamPermissionRow>, MemberWriteError> {
        let client = self.store.session().await?;
        let team_ids = team_ids.to_vec();
        let params: [&(dyn ToSql + Sync); 1] = [&team_ids];
        let rows = client
            .query(BY_IDS_SQL, &params)
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        rows.iter().map(permission_row).collect()
    }

    async fn page_after(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TeamPermissionRow>, MemberWriteError> {
        let client = self.store.session().await?;
        let cursor = cursor.map(str::to_owned);
        let limit = i64::try_from(limit).map_or(i64::MAX, |value| value);
        let params: [&(dyn ToSql + Sync); 2] = [&cursor, &limit];
        let rows = client
            .query(PAGE_SQL, &params)
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        rows.iter().map(permission_row).collect()
    }

    // Prisma's batch_ commits every update of one page together; a later page's failure leaves it intact.
    async fn write_permissions(
        &self,
        updates: &[TeamPermissionUpdate],
    ) -> Result<(), MemberWriteError> {
        let mut client = self.store.session().await?;
        let transaction = client
            .transaction()
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        for update in updates {
            let permissions = update.permissions.clone();
            let params: [&(dyn ToSql + Sync); 2] = [&update.team_id, &permissions];
            transaction
                .execute(UPDATE_SQL, &params)
                .await
                .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        }
        transaction
            .commit()
            .await
            .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
        Ok(())
    }
}

fn decode_team(row: &Row) -> Result<LiteLLMTeamTable, MemberWriteError> {
    let text: String = row
        .try_get(0)
        .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
    LiteLLMTeamTable::decode_row(&text)
        .map_err(|_| MemberWriteError::Internal(InternalFailure::TeamRow))
}

fn permission_row(row: &Row) -> Result<TeamPermissionRow, MemberWriteError> {
    let team_id: String = row
        .try_get(0)
        .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
    let team_member_permissions: Option<Vec<String>> = row
        .try_get(1)
        .map_err(|driver| MemberWriteError::from(backend::<Infallible>(driver)))?;
    Ok(TeamPermissionRow {
        team_id,
        team_member_permissions,
    })
}
