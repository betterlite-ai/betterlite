use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::{CredentialRows, CredentialScope};
use betterlite_db::postgres_store::errors::DbError;
use std::future::Future;

pub(super) struct LazyRows<'store, Rows>(pub(super) Option<&'store Rows>);

impl<Rows> LazyRows<'_, Rows>
where
    Rows: CredentialRows,
{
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

impl<Rows> CredentialRows for LazyRows<'_, Rows>
where
    Rows: CredentialRows,
{
    fn find_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<JsonData>, McpTableError>> + Send {
        self.run(move |rows| rows.find_credential(user_id, server_id))
    }
    fn find_credentials(
        &self,
        scope: CredentialScope<'_>,
    ) -> impl Future<Output = Result<Vec<JsonData>, McpTableError>> + Send {
        self.run(move |rows| rows.find_credentials(scope))
    }
    fn upsert_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential_b64: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        self.run(move |rows| rows.upsert_credential(user_id, server_id, credential_b64))
    }
    fn delete_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<(), McpTableError>> + Send {
        self.run(move |rows| rows.delete_credential(user_id, server_id))
    }
}
