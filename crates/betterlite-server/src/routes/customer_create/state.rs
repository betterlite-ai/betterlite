use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_server_management::customer_create::cache::EndUserCacheEviction;
use betterlite_server_management::customer_create::store::CustomerStore;
use jiff::tz::TimeZoneDatabase;

use crate::api::proxy_diagnostics::BugReportNotices;

// The collaborators both write handlers read, built once from the booted server.
pub(crate) struct CustomerRouteState {
    pub(crate) store: Option<Arc<dyn CustomerStore>>,
    pub(crate) cache: Arc<dyn EndUserCacheEviction>,
    pub(crate) router_configured: bool,
    pub(crate) model_names: Vec<String>,
    pub(crate) budget_reset: BudgetResetSettings,
    pub(crate) timezone: TimeZoneDatabase,
    pub(crate) diagnostics: Arc<BugReportNotices>,
}
