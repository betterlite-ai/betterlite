use std::sync::Arc;

use betterlite_server_management::customer_create::cache::EndUserCacheEviction;
use betterlite_server_management::customer_update::store::CustomerUpdateStore;

use crate::api::proxy_diagnostics::BugReportNotices;

// The collaborators both write handlers read, built once from the booted server.
pub(crate) struct CustomerUpdateRouteState {
    pub(crate) store: Option<Arc<dyn CustomerUpdateStore>>,
    pub(crate) cache: Arc<dyn EndUserCacheEviction>,
    pub(crate) diagnostics: Arc<BugReportNotices>,
}
