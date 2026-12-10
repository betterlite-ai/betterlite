use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::table_ops::access::{KEY_ATTRIBUTE, TEAM_ATTRIBUTE, USER_ATTRIBUTE};
use betterlite_db::table_ops::reads::keys::KeyReads as _;
use betterlite_db::table_ops::reads::teams::TeamReads as _;
use betterlite_db::table_ops::reads::users::UserReads as _;
use betterlite_db::table_ops::rows::RowDecoder as _;
use betterlite_db::table_ops::{
    ConfigParamInvalidator, FailureFuture, FailureSink, InvalidateFuture, TableFailureEvent,
    TableOps, TablePorts, TableSettings,
};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::tool_spend::RetryPause;
use tokio::time::sleep;

use crate::user_info::source::{AdminRows, UserInfoStore, UserInfoStoreError, decode_admin_rows};

// find_unique(where={"user_id": target}, include={"object_permission": True})
const USER_PERMISSION_SQL: &str = r#"SELECT row_to_json(x)::text FROM (SELECT u.*, CASE WHEN o."object_permission_id" IS NULL THEN NULL ELSE to_jsonb(o.*) END AS object_permission FROM "LiteLLM_UserTable" u LEFT JOIN "LiteLLM_ObjectPermissionTable" o ON u."object_permission_id" = o."object_permission_id" WHERE u."user_id" = $1) x"#;
// the one admin query for all teams and all non-dashboard keys, still shaped like query_raw's row list
const ADMIN_SQL: &str = r#"SELECT COALESCE(json_agg(x), '[]'::json)::text FROM (SELECT (SELECT json_agg(t.*) FROM "LiteLLM_TeamTable" t) AS teams, (SELECT json_agg(k.*) FROM "LiteLLM_VerificationToken" k WHERE k."team_id" != 'litellm-dashboard' OR k."team_id" IS NULL) AS keys) x"#;
// find_unique's include({"organization_memberships": True}) arrives as a list, empty when the user has none
const ORGANIZATION_MEMBERSHIPS_SQL: &str = r#"SELECT COALESCE(json_agg(m.*), '[]'::json)::text FROM "LiteLLM_OrganizationMembership" m WHERE m."user_id" = $1"#;

pub struct PostgresUserInfoStore {
    pub store: PostgresStore,
}

impl PostgresUserInfoStore {
    async fn text_row(
        &self,
        sql: &str,
        user_id: &str,
    ) -> Result<Option<String>, UserInfoStoreError> {
        let session = self.store.session().await?;
        let row = session.query_opt(sql, &[&user_id]).await.map_err(backend)?;
        let Some(found) = row else {
            return Ok(None);
        };
        Ok(Some(found.try_get(0).map_err(backend)?))
    }
}

#[async_trait]
impl UserInfoStore for PostgresUserInfoStore {
    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        let client = StoreTableClient {
            store: &self.store,
            attributes: &[USER_ATTRIBUTE, KEY_ATTRIBUTE, TEAM_ATTRIBUTE],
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
        let Some(mut row) = operations.user_unique(user_id).await? else {
            return Ok(None);
        };
        // the relation include is a list of rows, so even an empty one serializes as []
        let memberships = self
            .text_row(ORGANIZATION_MEMBERSHIPS_SQL, user_id)
            .await?
            .unwrap_or_else(|| String::from("[]"));
        row.organization_memberships = Some(serde_json::from_str(&memberships)?);
        Ok(Some(row))
    }

    async fn user_with_object_permission(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserInfoStoreError> {
        let Some(text) = self.text_row(USER_PERMISSION_SQL, user_id).await? else {
            return Ok(None);
        };
        Ok(Some(LiteLLMUserTable::decode_row(&text)?))
    }

    async fn keys(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UserInfoStoreError> {
        let client = StoreTableClient {
            store: &self.store,
            attributes: &[USER_ATTRIBUTE, KEY_ATTRIBUTE, TEAM_ATTRIBUTE],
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
        Ok(operations.keys_for_user(user_id).await?)
    }

    async fn teams(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserInfoStoreError> {
        let client = StoreTableClient {
            store: &self.store,
            attributes: &[USER_ATTRIBUTE, KEY_ATTRIBUTE, TEAM_ATTRIBUTE],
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
        Ok(operations.teams_by_ids(team_ids).await?)
    }

    async fn admin_rows(&self) -> Result<AdminRows, UserInfoStoreError> {
        let session = self.store.session().await?;
        let rows = session.query(ADMIN_SQL, &[]).await.map_err(backend)?;
        let Some(row) = rows.first() else {
            return Err(UserInfoStoreError::AdminRowsMissing);
        };
        let text: String = row.try_get(0).map_err(backend)?;
        let value: JsonData = serde_json::from_str(&text)?;
        Ok(decode_admin_rows(&value)?)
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
