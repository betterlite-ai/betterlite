use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;

use crate::api::proxy_diagnostics::BugReportNotices;

// The routed stores and the diagnostics handle_exception_on_proxy reports through, built once.
pub(crate) struct CustomerReadState {
    pub(crate) database: Option<RoutedStores>,
    pub(crate) diagnostics: Arc<BugReportNotices>,
}
