use std::sync::Arc;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

// The shared store and the reset clock's settings, resolved once when the router is built.
pub(crate) struct BudgetApiState {
    pub(crate) store: Option<Arc<dyn BudgetStore>>,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}
