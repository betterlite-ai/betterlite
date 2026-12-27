use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::database_failures::metrics::WallClock;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::ptu::rollup::alert::OperatorAlert;
use betterlite_db::ptu::rollup::scheduled::PTU_ROLLUP_LOCK_TTL_SECONDS;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{
    LockCache, LockCacheError, LockScript, NoPodLockEventSink, PodLockManager,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_management::jobs::ptu::PTU_ROLLUP_SCHEDULE;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::jobs::ptu::snapshot::{CatalogSnapshot, PtuDeployments as _};
use betterlite_server_management::jobs::ptu::task::{PtuRollupInputs, ScheduledPtuRollup};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use uuid::Uuid;

use super::super::ptu_rollup::{PtuRollup, RouterDeployments};
use super::support::lock;
use super::tuning_baseline::router_handle;
use crate::background_jobs::ports::PtuRollupJobs as _;
use crate::config_boot::test_support::capture_logs;

struct AlwaysAttribution(bool);

#[async_trait]
impl PtuAttribution for AlwaysAttribution {
    async fn enabled(&self) -> bool {
        self.0
    }
}

struct FixedWallClock;

impl WallClock for FixedWallClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-03-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the test has no alert sink")]
struct NoAlertError;

struct NoAlert;

impl OperatorAlert for NoAlert {
    type Error = NoAlertError;

    fn send<'message>(
        &'message self,
        _message: &'message str,
    ) -> BoxFuture<'message, Result<(), NoAlertError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct RecordingLease {
    owner: Mutex<Option<String>>,
    acquired: Mutex<Vec<String>>,
}

impl RecordingLease {
    fn acquired(&self) -> Vec<String> {
        lock(&self.acquired).clone()
    }
}

impl LockCache for RecordingLease {
    fn get_owner(
        &self,
        _key: &str,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, LockCacheError>> + Send {
        ready(Ok(lock(&self.owner).clone().map(String::into_bytes)))
    }

    fn set_owner_if_absent(
        &self,
        _key: &str,
        owner: &str,
        _ttl_seconds: i64,
    ) -> impl Future<Output = Result<bool, LockCacheError>> + Send {
        let mut held = lock(&self.owner);
        if held.is_some() {
            return ready(Ok(false));
        }
        *held = Some(owner.to_owned());
        drop(held);
        lock(&self.acquired).push(owner.to_owned());
        ready(Ok(true))
    }

    fn delete(&self, _key: &str) -> impl Future<Output = Result<i64, LockCacheError>> + Send {
        let removed = lock(&self.owner).take();
        ready(Ok(i64::from(removed.is_some())))
    }

    fn compare_and_delete_script(&self) -> Option<Arc<dyn LockScript>> {
        None
    }
}

fn rollup(
    lease: &Arc<RecordingLease>,
    enabled: bool,
) -> Arc<ScheduledPtuRollup<RecordingLease, NoAlert>> {
    let manager = PodLockManager::new(
        Some(Arc::clone(lease)),
        PTU_ROLLUP_LOCK_TTL_SECONDS,
        Arc::new(NoPodLockEventSink),
        PodId::try_from(Uuid::new_v4()).unwrap(),
    );
    Arc::new(ScheduledPtuRollup {
        inputs: PtuRollupInputs {
            store: PostgresStore { pool: None },
            deployments: Arc::new(CatalogSnapshot::default()),
            lock: Arc::new(manager),
            alerts: None,
            attribution: Arc::new(AlwaysAttribution(enabled)),
            clock: Arc::new(FixedWallClock),
        },
    })
}

#[tokio::test]
async fn registration_is_none_without_ptu_config() {
    let lease = Arc::new(RecordingLease::default());
    let (logs, _guard) = capture_logs();
    let port = PtuRollup::new(rollup(&lease, false));
    assert!(port.registration().await.is_none());
    assert!(lease.acquired().is_empty());
    assert!(!logs.contents().contains("PTU rollup job scheduled"));
}

#[tokio::test]
async fn registration_returns_the_daily_schedule_with_ptu_config() {
    let lease = Arc::new(RecordingLease::default());
    let (logs, _guard) = capture_logs();
    let port = PtuRollup::new(rollup(&lease, true));
    let registration = port.registration().await.expect("attribution is on");
    assert_eq!(registration.schedule, PTU_ROLLUP_SCHEDULE);
    assert_eq!(registration.schedule.id, "ptu_flat_cost_rollup_job");
    assert_eq!(registration.schedule.crontab, "15 0 * * *");
    assert_eq!(registration.schedule.timezone, "UTC");
    assert!(registration.schedule.replace_existing);
    assert_eq!(registration.schedule.misfire_grace_seconds, None);
    assert!(
        logs.contents()
            .contains("PTU rollup job scheduled at 00:15 UTC daily")
    );
}

#[test]
fn router_deployments_are_empty_before_a_router_is_installed() {
    let deployments = RouterDeployments {
        router: Arc::new(RouterHandle::default()),
    };
    assert!(deployments.snapshot().entries.is_empty());
}

#[tokio::test]
async fn router_deployments_read_the_installed_router_model_list() {
    let spec = DeploymentSpec::new(
        "ptu-model".to_owned(),
        JsonObject::new(),
        JsonObject::new(),
        JsonObject::new(),
        || "ptu-id".to_owned(),
    )
    .unwrap();
    let deployments = RouterDeployments {
        router: router_handle(vec![spec]),
    };

    let entries = deployments.snapshot().entries;

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].model_name, "ptu-model");
}
