#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::spend_increments::SpendIncrementInput;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::spend_storage::SpendUpdates;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::collector_producer::PublishOutcome;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_redis::request_batch::batches::RequestRedisBatches;
use rust_decimal::Decimal;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::shadow::{ShadowReadFuture, ShadowSpend, ShadowWriteFuture};
use super::{SpendSettings, SpendStartup, SpendTrackerParts, start};
use crate::alerting::budget_alerts::CustomerSpend;
use crate::spend::callbacks::logger::CALLBACK_NAME;
use crate::spend::callbacks::ports::{
    CallbackAlerts, CallbackCounters, CallbackSpend, CallbackSpendWrite,
};
use crate::spend::estimates::ports::SystemClock;
use crate::spend::settlement::ports::{CounterBatchScope, ReservationSettlement};
use crate::spend_cache_update::SpendCacheUpdateError;
use crate::spend_cache_update::cache::{ArmedSpendRead, SpendCache};

struct FakeWrite;

#[async_trait]
impl CallbackSpendWrite for FakeWrite {
    async fn write(&self, _spend: &CallbackSpend<'_>) -> bool {
        true
    }
}

struct FakeCounters;

impl CallbackCounters for FakeCounters {
    fn increment<'call>(
        &'call self,
        _input: &'call SpendIncrementInput<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send + 'call>> {
        Box::pin(async { Ok(()) })
    }
}

struct FakeCache;

#[async_trait]
impl SpendCache for FakeCache {
    fn management_ttl(&self) -> f64 {
        60.0
    }

    fn declare(
        &self,
        _keys: &[String],
        _batches: &RequestRedisBatches,
    ) -> Result<Option<ArmedSpendRead>, SpendCacheUpdateError> {
        Ok(None)
    }

    async fn read(
        &self,
        keys: &[String],
        _local_only: bool,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        Ok(vec![None; keys.len()])
    }

    async fn resolve(
        &self,
        _armed: ArmedSpendRead,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        Ok(Vec::new())
    }

    async fn cached_key(&self, _key: &str) -> Option<Json> {
        None
    }

    async fn write(&self, _entries: &[(String, Json)], _ttl: f64, _local_only: bool) {}
}

struct Hold;

impl ScopeHold for Hold {}

struct FakeBatch;

impl CounterBatchScope for FakeBatch {
    fn open(&self, _counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(Hold)
    }
}

struct FakeAlerts;

#[async_trait]
impl CallbackAlerts for FakeAlerts {
    async fn customer_spend(&self, _spend: CustomerSpend<'_>) {}

    async fn failed_tracking(&self, _error_message: &str, _failing_model: &str) {}
}

struct FakeSettlement;

#[async_trait]
impl ReservationSettlement for FakeSettlement {
    async fn reconcile(
        &self,
        _reservation: &ReservationHandle,
        _actual_cost: Decimal,
        _finality: ReservationFinality,
        _mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        Ok(())
    }

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        Ok(())
    }

    async fn invalidate(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        Ok(())
    }
}

fn shadow_spend() -> ShadowSpend {
    ShadowSpend {
        read_spend: Arc::new(
            |_key: String, fallback: Decimal, _max: Decimal| -> ShadowReadFuture {
                Box::pin(async move { Ok(fallback) })
            },
        ),
        write_spend: Arc::new(|_key: String, _cost: Decimal| -> ShadowWriteFuture {
            Box::pin(async { Ok(()) })
        }),
    }
}

fn parts() -> SpendTrackerParts {
    SpendTrackerParts {
        write: Arc::new(FakeWrite),
        counters: Arc::new(FakeCounters),
        cache: Arc::new(FakeCache),
        batch: Arc::new(FakeBatch),
        updates: None,
        alerts: Arc::new(FakeAlerts),
        identity: None,
        deployments: None,
        cache_configured: true,
    }
}

fn database() -> Arc<PostgresStore> {
    Arc::new(PostgresStore { pool: None })
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn names(registry: &CallbackRegistry, list: CallbackList) -> Vec<String> {
    registry
        .list_identities(list)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect()
}

struct Harness {
    registry: CallbackRegistry,
    tasks: TaskTracker,
}

fn harness() -> Harness {
    Harness {
        registry: CallbackRegistry::new(10),
        tasks: TaskTracker::new(),
    }
}

async fn run(
    harness: &mut Harness,
    database: Option<Arc<PostgresStore>>,
    parts: Option<SpendTrackerParts>,
    environment: &BTreeMap<String, String>,
) -> Option<super::SpendProducerHandle> {
    let (_, tracebacks) = watch::channel(TracebackPolicy::default());
    start(SpendStartup {
        database,
        settlement: Arc::new(FakeSettlement),
        shadow_spend: shadow_spend(),
        parts,
        picker: SpendSettings {
            registry: &mut harness.registry,
            environment,
            spend_updates: SpendUpdates::Allowed,
            store_bodies: false,
            end_user: EndUserCostTrackingSettings::default(),
            tasks: harness.tasks.clone(),
            clock: Arc::new(SystemClock),
            tracebacks,
        },
    })
    .await
}

async fn finish(harness: Harness) {
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn without_a_database_nothing_registers() {
    let mut harness = harness();
    let handle = run(&mut harness, None, Some(parts()), &environment()).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn without_parts_nothing_registers() {
    let mut harness = harness();
    let handle = run(&mut harness, Some(database()), None, &environment()).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn with_parts_the_logger_registers_in_the_callback_and_success_lists_once() {
    let mut harness = harness();
    let handle = run(
        &mut harness,
        Some(database()),
        Some(parts()),
        &environment(),
    )
    .await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Callbacks),
        vec![CALLBACK_NAME.to_owned()]
    );
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn an_enabled_collector_returns_a_handle_that_drains_and_keeps_the_registration() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert("LITELLM_COLLECTOR_ENABLED".to_owned(), "true".to_owned());
    environment.insert(
        "LITELLM_COLLECTOR_ADDRESS".to_owned(),
        format!(
            "unix://{}/b069-collector.sock",
            std::env::temp_dir().display()
        ),
    );
    environment.insert(
        "LITELLM_COLLECTOR_DRAIN_TIMEOUT_SECONDS".to_owned(),
        "0.2".to_owned(),
    );
    let started = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    let handle = started.expect("an enabled collector builds a producer");
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    handle.drain().await;
    let outcome = handle
        .producer
        .lock()
        .await
        .publish(b"{}".to_vec(), &CancellationToken::new())
        .await
        .expect("a publish after the drain is answered");
    assert_ne!(outcome, PublishOutcome::Queued);
    finish(harness).await;
}

#[tokio::test]
async fn a_bad_polling_setting_keeps_the_callback_unregistered() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert(
        "BACKGROUND_INTERACTION_COST_POLL_INITIAL_INTERVAL_SECONDS".to_owned(),
        "not-a-number".to_owned(),
    );
    let handle = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn a_remote_collector_address_keeps_the_callback_in_process() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert("LITELLM_COLLECTOR_ENABLED".to_owned(), "true".to_owned());
    environment.insert(
        "LITELLM_COLLECTOR_ADDRESS".to_owned(),
        "tcp://10.0.0.1:4000".to_owned(),
    );
    let handle = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Callbacks),
        vec![CALLBACK_NAME.to_owned()]
    );
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}
