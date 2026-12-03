use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use betterlite_db::postgres_store::errors::DbError;
use std::future::Future;

pub(super) struct LazyRows<'store, Rows>(pub(super) Option<&'store Rows>);

impl<Rows: CredentialRows> LazyRows<'_, Rows> {
    async fn run<'rows, Output, Call, Pending>(
        &'rows self,
        call: Call,
    ) -> Result<Output, McpTableError>
    where
        Call: FnOnce(&'rows Rows) -> Pending + Send,
        Pending: Future<Output = Result<Output, McpTableError>> + Send,
    {
        let rows = self
            .0
            .ok_or(McpTableError::Database(DbError::NoDbConnected))?;
        call(rows).await
    }
}

impl<Rows: CredentialRows> CredentialRows for LazyRows<'_, Rows> {
    async fn find_credential(
        &self,
        user: &str,
        server: &str,
    ) -> Result<Option<JsonData>, McpTableError> {
        self.run(|rows| rows.find_credential(user, server)).await
    }
    async fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> Result<Vec<JsonData>, McpTableError> {
        self.run(|rows| rows.find_credentials(scope)).await
    }
    async fn upsert_credential(
        &self,
        user: &str,
        server: &str,
        value: &str,
    ) -> Result<(), McpTableError> {
        self.run(|rows| rows.upsert_credential(user, server, value))
            .await
    }
    async fn delete_credential(&self, user: &str, server: &str) -> Result<(), McpTableError> {
        self.run(|rows| rows.delete_credential(user, server)).await
    }
}
