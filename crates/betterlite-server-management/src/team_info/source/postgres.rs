use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::table::TOKEN_TABLE_ATTRIBUTE;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings, reads::keys::KeyReads as _, rows::RowDecoder as _,
};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::tool_spend::RetryPause;
use tokio::time::sleep;

use crate::team_limits::memberships::all_team_memberships;
use crate::team_list_query::read::access_group_resources;

use super::{TeamInfoStore, TeamInfoStoreError, UserRow};

const TEAM_SQL: &str = "SELECT (to_jsonb(x) || jsonb_build_object('admins', COALESCE(to_jsonb(x.\"admins\"), '[]'::jsonb), 'members', COALESCE(to_jsonb(x.\"members\"), '[]'::jsonb), 'models', COALESCE(to_jsonb(x.\"models\"), '[]'::jsonb)))::text FROM (SELECT t.*, (SELECT (to_jsonb(m) - 'aliases') || jsonb_build_object('model_aliases', CASE WHEN jsonb_typeof(m.\"aliases\") = 'string' THEN (m.\"aliases\" #>> '{}')::jsonb ELSE m.\"aliases\" END) FROM \"LiteLLM_ModelTable\" AS m WHERE m.\"id\" = t.\"model_id\") AS litellm_model_table, to_jsonb(o.*) AS object_permission, to_jsonb(org.*) AS litellm_organization_table FROM \"LiteLLM_TeamTable\" t LEFT JOIN \"LiteLLM_ObjectPermissionTable\" o ON t.\"object_permission_id\" = o.\"object_permission_id\" LEFT JOIN \"LiteLLM_OrganizationTable\" org ON t.\"organization_id\" = org.\"organization_id\" WHERE t.\"team_id\" = $1) x";
const USERS_SQL: &str = "SELECT row_to_json(u)::text FROM \"LiteLLM_UserTable\" u WHERE u.\"user_id\" = ANY($1::text[])";
const BUDGET_SQL: &str =
    "SELECT row_to_json(b)::text FROM \"LiteLLM_BudgetTable\" b WHERE b.\"budget_id\" = $1";

// team_info's reads: the team row, B8397's keys, B803's memberships, a budget row, users and groups.
pub struct PostgresTeamInfoStore<'store> {
    pub store: &'store PostgresStore,
    pub availability: &'store Availability,
}

impl PostgresTeamInfoStore<'_> {
    const fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store,
            reader: self.store,
            availability: self.availability,
        }
    }

    async fn optional_json(
        &self,
        sql: &str,
        value: &str,
    ) -> Result<Option<String>, TeamInfoStoreError> {
        let session = self.store.session().await?;
        let row = session.query_opt(sql, &[&value]).await.map_err(backend)?;
        let Some(found) = row else {
            return Ok(None);
        };
        Ok(Some(found.try_get(0).map_err(backend)?))
    }
}

#[async_trait]
impl TeamInfoStore for PostgresTeamInfoStore<'_> {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError> {
        let Some(text) = self.optional_json(TEAM_SQL, team_id).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text)?))
    }

    async fn keys(
        &self,
        team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError> {
        let client = StoreTableClient {
            store: self.store,
            attributes: &[TOKEN_TABLE_ATTRIBUTE],
        };
        let operations = TableOps {
            database: Some(WriterPinnedClient::Writer(&client)),
            ports: TablePorts {
                clock: &SystemWriteClock,
                jitter: &NoJitter,
                pause: &NoPause,
                sink: &NoSink,
                invalidator: &NoInvalidator,
            },
            settings: TableSettings::default(),
        };
        Ok(operations.keys_for_team(team_id, limit).await?)
    }

    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError> {
        Ok(all_team_memberships(self.store, &[team_id.to_owned()], None).await?)
    }

    async fn budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError> {
        let Some(text) = self.optional_json(BUDGET_SQL, budget_id).await? else {
            return Ok(None);
        };
        Ok(Some(LiteLLMBudgetTableFull::decode_row(&text)?))
    }

    async fn users(&self, user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError> {
        let session = self.store.session().await?;
        let ids = user_ids.to_vec();
        let rows = session.query(USERS_SQL, &[&ids]).await.map_err(backend)?;
        let mut users = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(backend)?;
            users.push(serde_json::from_str(&text)?);
        }
        Ok(users)
    }

    async fn access_groups(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError> {
        Ok(access_group_resources(Some(self.client()), ids).await?)
    }
}

// Jitter only spaces out a retry pause; a zero draw keeps the same tries and budget.
struct NoJitter;

impl JitterSource for NoJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

struct NoPause;

impl RetryPause for NoPause {
    fn pause(&self, delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(sleep(delay))
    }
}

// These reads never write, so no failure can reach the sink or the config invalidator.
struct NoSink;

impl FailureSink<Infallible> for NoSink {
    fn record(&self, _event: TableFailureEvent<'_, Infallible>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

struct NoInvalidator;

impl ConfigParamInvalidator for NoInvalidator {
    fn invalidate_param<'call>(&'call self, _param_name: &'call str) -> InvalidateFuture<'call> {
        Box::pin(async {})
    }
}
mod tests;
