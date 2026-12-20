use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_server_management::tag_writes::ports::{
    DeploymentLookup, TagCacheEviction, TagStore,
};
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use super::budget::TagBudgetTable;

// The store, cache, deployment index and budget collaborators resolved once when the router is built.
pub(crate) struct TagWriteState {
    pub(crate) store: Option<Arc<dyn TagStore>>,
    pub(crate) cache: Arc<dyn TagCacheEviction>,
    pub(crate) deployments: Arc<dyn DeploymentLookup>,
    pub(crate) budgets: Option<Arc<dyn BudgetStore>>,
    pub(crate) budget_table: Arc<TagBudgetTable>,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
    pub(crate) router_configured: bool,
}

// The server's auth cache is not reachable from this binary yet, so there is nothing to evict; B1603.yaml records it.
pub(crate) struct NoopTagCache;

#[async_trait]
impl TagCacheEviction for NoopTagCache {
    async fn evict(&self, _cache_keys: &[String]) {}
}
