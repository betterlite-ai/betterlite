use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

// Everything the six budget routes read besides the request and caller: the shared store, and the reset clock's
// settings and timezone database, resolved once when the router is built.
pub(crate) struct BudgetApiState {
    pub(crate) store: Option<Arc<dyn BudgetStore>>,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}
