use crate::proxy_state::{ProxyState, ProxyStateVariable};
use betterlite_db::auth_reconnect::serving::{ReaderRecreate, ReaderRecreateFailure};
use betterlite_db::database_refresh::handle::PoolFuture;
use betterlite_db::db_lifecycle::ProxyStateSink;
use betterlite_server_ops::database_startup::refresh::CredentialRefresh;
use std::sync::Arc;
pub(crate) struct ReaderRefresh {
    pub(crate) refresh: Arc<dyn CredentialRefresh>,
}
impl ReaderRecreate for ReaderRefresh {
    fn recreate(&self) -> PoolFuture<'_, (), ReaderRecreateFailure> {
        Box::pin(async move {
            self.refresh
                .recreate()
                .await
                .map_err(|error| ReaderRecreateFailure {
                    source: error.source,
                })
        })
    }
}
impl ProxyStateSink for ProxyState {
    fn set_spend_logs_row_count(&self, row_count: i64) {
        self.set_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount, row_count);
    }
}
mod tests;
