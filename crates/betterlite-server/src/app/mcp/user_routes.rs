mod credentials;
mod env;
mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::server_reads::get_mcp_server;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_mcp::registry::resolution::{DbLookup, LookupFuture, ResolveError};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use super::state::McpState;
use super::tokens::per_user::Credentials;
use crate::state::ServerState;

// key auth buffers a request body on these routes before dispatch, so the route gate starts their deadline
pub(crate) const BODY_PATHS: [&str; 3] = [
    "/v1/mcp/server/{server_id}/user-credential",
    "/v1/mcp/server/{server_id}/oauth-user-credential",
    "/v1/mcp/server/{server_id}/user-env-vars",
];

// B4711's and B4713's tables over the stores and the cipher the per-user token reads already use
struct Rows {
    credentials: Arc<Credentials>,
}

impl Rows {
    fn table(&self) -> Result<McpTableStore<'_>, McpTableError> {
        McpTableStore::new(
            self.credentials.stores.as_ref().map(RoutedStores::client),
            redis_config_change_publisher(None),
        )
    }
}

impl DbLookup for Rows {
    fn db_table<'lookup>(
        &'lookup self,
        server_id: &'lookup str,
    ) -> LookupFuture<'lookup, Option<McpServerTable>> {
        Box::pin(async move {
            let table = self.table()?;
            get_mcp_server(&table, &self.credentials.cipher, server_id)
                .await
                .map_err(ResolveError::from)
        })
    }
}

pub(super) fn routes(mcp: &McpState, state: &ServerState) -> Router {
    // compose already logged the failed caller build, and no route can authorize a server without it
    let Ok(callers) = &mcp.identity.callers else {
        return Router::new();
    };
    let rows = Arc::new(Rows {
        credentials: Arc::clone(&mcp.tokens.credentials),
    });
    credentials::routes(mcp, state, callers, &rows).merge(env::routes(mcp, state, callers, &rows))
}
