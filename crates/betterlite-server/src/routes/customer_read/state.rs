use std::sync::Arc;

use betterlite_db::postgres_store::session::PostgresStore;

use crate::api::proxy_diagnostics::BugReportNotices;

// The read database and the diagnostics handle_exception_on_proxy reports through, built once.
pub(crate) struct CustomerReadState {
    pub(crate) database: Option<Arc<PostgresStore>>,
    pub(crate) diagnostics: Arc<BugReportNotices>,
}
