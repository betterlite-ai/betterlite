#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::routes::tests::empty_config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::model_block::reload::WriteReload as _;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_reload::live_ids::live_model_ids_snapshot;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use rstest::rstest;
use tokio::time::Instant;

use super::{RELOAD_DEADLINE, SyncReload};
use crate::proxy_router::tests::router_over;
use crate::routes::tests::executor_and_shared;

struct CountingSync {
    gate: ModelReconcileLock,
    calls: AtomicUsize,
    stalls: bool,
}

impl DeploymentSyncPort for CountingSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(pending())
    }

    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            assert!(self.gate.try_lock().is_err());
            assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 1);
            if self.stalls {
                pending::<()>().await;
            }
            ReconcileOutcome {
                still_desired: Some(BTreeSet::from(["written".to_owned()])),
                live_after: Some(BTreeSet::new()),
            }
        })
    }
}

impl ModelEviction for CountingSync {
    fn remove_catalog_entries(&self, _ids: &BTreeSet<String>) {}

    fn delete_deployment(&self, id: &str) {
        assert!(self.gate.try_lock().is_err());
        assert_eq!(id, "marker");
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[rstest]
#[case::reconciled(false, Duration::ZERO)]
#[case::stalled(true, RELOAD_DEADLINE)]
#[tokio::test(start_paused = true)]
async fn automatic_router_pipeline_behaviors(#[case] stalls: bool, #[case] waited: Duration) {
    let config = empty_config();
    let entries = serde_json::from_str(r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/quality_router","quality_router_config":{"available_models":["fast"],"default_model":"fast"}},"model_info":{"id":"marker","db_model":true}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"plain","db_model":true}}
    ]"#).unwrap();
    let (_executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    assert!(shared.router.install(router_over(&config, entries)));
    let sync = Arc::new(CountingSync {
        gate: shared.model_reconcile_lock.clone(),
        calls: AtomicUsize::new(0),
        stalls,
    });
    shared.model_sync.deployment_sync = Arc::<CountingSync>::clone(&sync);
    shared.model_sync.eviction = Arc::<CountingSync>::clone(&sync);
    let database = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let (mut reload, before) =
        SyncReload::prepare(&shared, Some(&database), &config.general_settings.cipher);
    let ids = live_model_ids_snapshot(before.as_ref());
    assert_eq!(
        ids,
        BTreeSet::from(["marker".to_owned(), "plain".to_owned()])
    );
    let started = Instant::now();
    let outcome = reload.reload_after_write().await;
    let elapsed = started.elapsed();
    assert_eq!(sync.calls.load(Ordering::SeqCst), 2);
    assert!(elapsed >= waited);
    assert!(elapsed < waited.saturating_add(Duration::from_secs(1)));
    assert_eq!(
        outcome.still_desired,
        (!stalls).then(|| BTreeSet::from(["written".to_owned()]))
    );
    assert_eq!(
        outcome.live_after,
        Some(if stalls { ids } else { BTreeSet::new() })
    );
}
