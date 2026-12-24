use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::ptu::rollup::alert::OperatorAlert;
use betterlite_db::queues::pod_lock::LockCache;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_management::jobs::ptu::PtuRollupRegistration;
use betterlite_server_management::jobs::ptu::snapshot::{CatalogSnapshot, PtuDeployments};
use betterlite_server_management::jobs::ptu::task::ScheduledPtuRollup;

use super::super::ports::PtuRollupJobs;

pub struct PtuRollup<L: LockCache + 'static, A: OperatorAlert + 'static> {
    rollup: Arc<ScheduledPtuRollup<L, A>>,
}

impl<L, A> PtuRollup<L, A>
where
    L: LockCache + 'static,
    A: OperatorAlert + 'static,
{
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(rollup: Arc<ScheduledPtuRollup<L, A>>) -> Self {
        Self { rollup }
    }
}

#[async_trait]
impl<L, A> PtuRollupJobs for PtuRollup<L, A>
where
    L: LockCache + 'static,
    A: OperatorAlert + 'static,
{
    async fn registration(&self) -> Option<PtuRollupRegistration> {
        self.rollup.registration().await
    }
}

// llm_router as run_scheduled_ptu_rollup reads it on each run: the installed router's model_list, none before a router exists
pub struct RouterDeployments {
    pub router: Arc<RouterHandle>,
}

impl PtuDeployments for RouterDeployments {
    fn snapshot(&self) -> CatalogSnapshot {
        self.router
            .get()
            .map_or_else(CatalogSnapshot::default, |router| {
                CatalogSnapshot::from_specs(&router.catalog_snapshot().models)
            })
    }
}
