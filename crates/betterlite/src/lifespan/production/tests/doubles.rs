use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::spend_queues::entity::SpendUpdateTransactions;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server::health_shared::background::DeploymentSource;
use betterlite_server::shared_ports::cache::{CacheAttachTargets, ConfigCacheSlot};
use betterlite_server::spend::runtime::SpendRuntime;
use betterlite_server_ops::coord_redis_boot::attach::{ConfigCacheTarget, UsageCacheTarget};

use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::{SpendFlushPassPort, SpendLogsPort};
use crate::job_scheduler::BoxFuture;
use crate::lifespan::production::shutdown::ProductionShutdown;

#[derive(Clone, Default)]
pub(super) struct AttachLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl AttachLog {
    pub(super) fn entries(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn push(&self, entry: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry.to_owned());
    }
}

struct RecordingUsage {
    name: &'static str,
    log: AttachLog,
}

impl UsageCacheTarget for RecordingUsage {
    fn attach_redis(&self, _redis: Arc<RedisCache>, _default_ttl: Option<f64>) {
        self.log.push(self.name);
    }
}

struct RecordingConfig {
    log: AttachLog,
}

impl ConfigCacheTarget for RecordingConfig {
    fn replace_redis(&self, _redis: Arc<RedisCache>) {
        self.log.push("config");
    }
}

impl ConfigCacheSlot for RecordingConfig {
    fn has_redis(&self) -> bool {
        false
    }

    fn as_target(&self) -> &dyn ConfigCacheTarget {
        self
    }
}

pub(super) fn recording_targets() -> (Arc<CacheAttachTargets>, AttachLog) {
    let log = AttachLog::default();
    let targets = CacheAttachTargets {
        spend_counter: Arc::new(RecordingUsage {
            name: "spend_counter",
            log: log.clone(),
        }),
        cli_sso: Arc::new(RecordingUsage {
            name: "cli_sso",
            log: log.clone(),
        }),
        config: Arc::new(RecordingConfig { log: log.clone() }),
        auth: Arc::new(RecordingUsage {
            name: "auth",
            log: log.clone(),
        }),
    };
    (Arc::new(targets), log)
}

#[derive(Default)]
pub(super) struct RecordingPass {
    calls: Mutex<Vec<u32>>,
    failing: AtomicBool,
}

impl RecordingPass {
    pub(super) fn failing() -> Self {
        let pass = Self::default();
        pass.failing.store(true, Ordering::SeqCst);
        pass
    }

    pub(super) fn calls(&self) -> Vec<u32> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SpendFlushPassPort for RecordingPass {
    fn commit_spend_updates(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(retries);
        let failing = self.failing.load(Ordering::SeqCst);
        Box::pin(async move {
            if failing {
                return Err(JobBodyError::Message {
                    message: String::from("spend flush failed"),
                });
            }
            Ok(())
        })
    }
}

pub(super) struct RecordingLogs {
    queued: AtomicI64,
    run_calls: AtomicUsize,
    failing: AtomicBool,
}

impl Default for RecordingLogs {
    fn default() -> Self {
        Self {
            queued: AtomicI64::new(0),
            run_calls: AtomicUsize::new(0),
            failing: AtomicBool::new(false),
        }
    }
}

impl RecordingLogs {
    pub(super) fn with_queued(queued: i64) -> Self {
        let logs = Self::default();
        logs.queued.store(queued, Ordering::SeqCst);
        logs
    }

    pub(super) fn failing() -> Self {
        let logs = Self::with_queued(1);
        logs.failing.store(true, Ordering::SeqCst);
        logs
    }

    pub(super) fn run_calls(&self) -> usize {
        self.run_calls.load(Ordering::SeqCst)
    }
}

impl SpendLogsPort for RecordingLogs {
    fn recover_parked_logs(&self) -> BoxFuture<'_, usize> {
        Box::pin(async { 0 })
    }

    fn queued_transactions(&self) -> i64 {
        self.queued.load(Ordering::SeqCst)
    }

    fn update_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(async { Ok(()) })
    }

    fn run_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.run_calls.fetch_add(1, Ordering::SeqCst);
        let failing = self.failing.load(Ordering::SeqCst);
        Box::pin(async move {
            if failing {
                return Err(JobBodyError::Message {
                    message: String::from("spend logs failed"),
                });
            }
            self.queued.store(0, Ordering::SeqCst);
            Ok(())
        })
    }
}

pub(super) fn test_shutdown() -> ProductionShutdown {
    ProductionShutdown::new(
        Arc::new(RecordingPass::default()),
        Arc::new(RecordingPass::default()),
        Arc::new(RecordingLogs::default()),
    )
}

pub(super) struct InspectingPass {
    runtime: Arc<SpendRuntime>,
    seen: Mutex<Vec<SpendUpdateTransactions>>,
}

impl InspectingPass {
    pub(super) fn new(runtime: Arc<SpendRuntime>) -> Self {
        Self {
            runtime,
            seen: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn seen(&self) -> Vec<SpendUpdateTransactions> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SpendFlushPassPort for InspectingPass {
    fn commit_spend_updates(&self, _retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        let transactions = self.runtime.entity.flush_aggregated_transactions().unwrap();
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(transactions);
        Box::pin(async { Ok(()) })
    }
}

pub(super) struct StaticDeployments(Vec<DeploymentSpec>);

impl StaticDeployments {
    pub(super) fn new(deployments: Vec<DeploymentSpec>) -> Self {
        Self(deployments)
    }
}

impl DeploymentSource for StaticDeployments {
    fn snapshot(&self) -> Option<Vec<DeploymentSpec>> {
        Some(self.0.clone())
    }
}

pub(super) fn deployment_spec(model_name: &str, model: &str, id: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        model_name.to_owned(),
        params,
        info,
        JsonObject::new(),
        || String::from("generated-id"),
    )
    .unwrap()
}
