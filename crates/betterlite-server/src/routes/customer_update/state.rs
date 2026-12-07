use std::sync::Arc;

use betterlite_server_management::customer_create::cache::EndUserCacheEviction;
use betterlite_server_management::customer_update::store::CustomerUpdateStore;

use crate::api::proxy_diagnostics::BugReportNotices;

// The endpoint each of the four paths answers with, set per route so one handler serves both bodies.
#[derive(Clone, Copy)]
pub(crate) enum CustomerOperation {
    Update,
    Delete,
}

// The collaborators both write handlers read, built once from the booted server.
pub(crate) struct CustomerUpdateRouteState {
    pub(crate) store: Option<Arc<dyn CustomerUpdateStore>>,
    pub(crate) cache: Arc<dyn EndUserCacheEviction>,
    pub(crate) diagnostics: Arc<BugReportNotices>,
}
