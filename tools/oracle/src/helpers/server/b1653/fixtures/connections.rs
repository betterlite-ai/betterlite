use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_server_management::proxy_request_contracts::coordination_redis::CoordinationRedisParams;
use betterlite_server_ops::coordination_redis_routes::probe::{
    DisposableRedis, DisposableRedisFactory, ProbeFailure,
};

use super::super::Probe;

#[derive(Default)]
pub(crate) struct ProbeCounters {
    pub(crate) built: AtomicUsize,
    pub(crate) pinged: AtomicUsize,
    pub(crate) disconnected: AtomicUsize,
}

pub(crate) struct CaseProbe {
    pub(crate) plan: Probe,
    pub(crate) message: String,
    pub(crate) counters: Arc<ProbeCounters>,
}

struct CaseRedis {
    plan: Probe,
    message: String,
    counters: Arc<ProbeCounters>,
}

#[async_trait]
impl DisposableRedisFactory for CaseProbe {
    async fn build(
        &self,
        _params: &CoordinationRedisParams,
    ) -> Result<Arc<dyn DisposableRedis>, ProbeFailure> {
        self.counters.built.fetch_add(1, Ordering::Relaxed);
        match self.plan {
            Probe::BuildError => Err(ProbeFailure {
                message: self.message.clone(),
            }),
            Probe::Healthy | Probe::Error => Ok(Arc::new(CaseRedis {
                plan: self.plan,
                message: self.message.clone(),
                counters: Arc::clone(&self.counters),
            })),
        }
    }
}

#[async_trait]
impl DisposableRedis for CaseRedis {
    async fn ping(&self) -> Result<(), ProbeFailure> {
        self.counters.pinged.fetch_add(1, Ordering::Relaxed);
        match self.plan {
            Probe::Error => Err(ProbeFailure {
                message: self.message.clone(),
            }),
            Probe::Healthy | Probe::BuildError => Ok(()),
        }
    }

    async fn disconnect(&self) -> Result<(), ProbeFailure> {
        self.counters.disconnected.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
