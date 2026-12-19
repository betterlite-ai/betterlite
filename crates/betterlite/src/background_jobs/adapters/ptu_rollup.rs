use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::ptu::rollup::alert::OperatorAlert;
use betterlite_db::queues::pod_lock::LockCache;
use betterlite_server_management::jobs::ptu::PtuRollupRegistration;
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
