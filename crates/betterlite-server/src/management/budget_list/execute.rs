use std::future::Future;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crate::list_api::plan::types::ListExecutor;
use crate::list_api::plan::types::Predicate;
use crate::list_api::plan::types::QueryPlan;

use super::item::BudgetListItem;
use super::store::BudgetListError;
use super::store::BudgetListStore;

// B1702's executor cannot fail, so a store failure is recorded here and the handler answers 500 after handle_list returns
pub(crate) struct StoreExecutor<'store> {
    store: &'store dyn BudgetListStore,
    failed: AtomicBool,
}

impl<'store> StoreExecutor<'store> {
    pub(crate) fn new(store: &'store dyn BudgetListStore) -> Self {
        Self {
            store,
            failed: AtomicBool::new(false),
        }
    }

    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    fn record_failure(&self, error: &BudgetListError) {
        tracing::error!(%error, "the budget list query failed");
        self.failed.store(true, Ordering::SeqCst);
    }
}

impl ListExecutor<BudgetListItem> for StoreExecutor<'_> {
    fn count(&self, where_: &[Predicate]) -> impl Future<Output = u64> + Send {
        async move {
            match self.store.count(where_).await {
                Ok(count) => count,
                Err(error) => {
                    self.record_failure(&error);
                    0
                }
            }
        }
    }

    fn find_many(&self, plan: &QueryPlan) -> impl Future<Output = Vec<BudgetListItem>> + Send {
        async move {
            if self.failed() {
                return Vec::new();
            }
            match self.store.find_many(plan).await {
                Ok(rows) => rows,
                Err(error) => {
                    self.record_failure(&error);
                    Vec::new()
                }
            }
        }
    }
}
