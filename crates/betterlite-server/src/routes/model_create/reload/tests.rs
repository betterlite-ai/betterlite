#![cfg(test)]

mod degraded;

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::routes::model_create::codec;
use crate::routes::tests::empty_config;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::model_block::reload::WriteReload as _;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_reload::live_ids::live_model_ids_snapshot;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use rstest::rstest;
use tokio::time::Instant;

use super::SyncReload;
use crate::proxy_router::tests::router_over;
use crate::routes::tests::executor_and_shared;
use betterlite_server_ops::deployment_sync_port::RELOAD_DEADLINE;

struct CountingSync {
    gate: ModelReconcileLock,
    calls: AtomicUsize,
    stalls: bool,
    expected_evictions: usize,
}

impl DeploymentSyncPort for CountingSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(pending())
    }

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            assert_eq!(self.expected_evictions, 0);
            let _guard = self.gate.try_lock().unwrap();
            self.reconcile().await
        })
    }

    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        assert_eq!(self.expected_evictions, 1);
        assert!(self.gate.try_lock().is_err());
        Box::pin(self.reconcile())
    }
}

impl CountingSync {
    async fn reconcile(&self) -> ReconcileOutcome {
        assert_eq!(
            self.calls.fetch_add(1, Ordering::SeqCst),
            self.expected_evictions
        );
        if self.stalls {
            pending::<()>().await;
        }
        ReconcileOutcome {
            still_desired: Some(BTreeSet::from(["written".to_owned()])),
            live_after: Some(BTreeSet::new()),
        }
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

use betterlite_config::types::Config;

fn repository<'db>(stores: &'db RoutedStores, config: &Config) -> ModelRepository<'db> {
    ModelRepository::new(
        Some(stores.client()),
        redis_config_change_publisher::<TableError>(None),
        None,
        codec(&config.general_settings.cipher),
    )
}

fn counting_server(config: &Config, evictions: usize, stalls: bool) -> (Shared, Arc<CountingSync>) {
    let entries = serde_json::from_str(r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/quality_router","quality_router_config":{"available_models":["fast"],"default_model":"fast"}},"model_info":{"id":"marker","db_model":true}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"plain","db_model":true}}
    ]"#).unwrap();
    let (_executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    assert!(shared.router.install(router_over(config, entries)));
    let sync = Arc::new(CountingSync {
        gate: shared.model_reconcile_lock.clone(),
        calls: AtomicUsize::new(0),
        stalls,
        expected_evictions: evictions,
    });
    shared.model_sync.deployment_sync = Arc::<CountingSync>::clone(&sync);
    shared.model_sync.eviction = Arc::<CountingSync>::clone(&sync);
    (shared, sync)
}

#[rstest]
#[case::created(0, Duration::ZERO)]
#[case::patched(1, Duration::ZERO)]
#[case::create_stalled(0, RELOAD_DEADLINE)]
#[case::patch_stalled(1, RELOAD_DEADLINE)]
#[tokio::test(start_paused = true)]
async fn automatic_router_pipeline_behaviors(#[case] evictions: usize, #[case] waited: Duration) {
    let stalls = !waited.is_zero();
    let config = empty_config();
    let (shared, sync) = counting_server(&config, evictions, stalls);
    let database = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let repo = repository(&database, &config);
    let (mut reload, before) = SyncReload::prepare(&shared, (evictions == 1).then_some(&repo));
    let ids = live_model_ids_snapshot(before.as_ref());
    assert_eq!(
        ids,
        BTreeSet::from(["marker".to_owned(), "plain".to_owned()])
    );
    let started = Instant::now();
    let outcome = reload.reload_after_write().await;
    let elapsed = started.elapsed();
    assert_eq!(
        sync.calls.load(Ordering::SeqCst),
        evictions.saturating_add(1)
    );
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

use std::sync::Mutex;

use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;
use crate::routing::strategy_registration::catalog::{Admission, release};
use crate::routing::strategy_registration::{start, strategy_snapshot};
use crate::state::ServerState;
use crate::state::shared::{Shared, StrategiesSlot};
use betterlite_prompts::message_content::Message;

// In-memory DB rows behind the write port. The serving handle and tagged registry are the server's.
struct CatalogSync {
    gate: ModelReconcileLock,
    serving: Arc<RouterHandle>,
    strategies: StrategiesSlot,
    desired: Mutex<Option<ProxyRouter>>,
}

impl ModelEviction for CatalogSync {
    fn remove_catalog_entries(&self, _ids: &BTreeSet<String>) {}

    fn delete_deployment(&self, id: &str) {
        assert!(self.gate.try_lock().is_err());
        let installed = self.serving.get().unwrap();
        let mut catalog = (*installed.catalog_snapshot()).clone();
        let index = catalog.id_index[id];
        let removed = catalog.remove(id, index).unwrap();
        release(self.strategies.get().unwrap(), &removed);
        *installed.catalog.write().unwrap() = Arc::new(catalog);
    }
}

impl DeploymentSyncPort for CatalogSync {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _result = self.add_with_outcome().await;
        })
    }

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            let _guard = self.gate.try_lock().unwrap();
            let desired = self.desired.lock().unwrap().take().unwrap();
            assert!(self.serving.install(desired));
            ReconcileOutcome::default()
        })
    }

    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        Box::pin(async move {
            assert!(self.gate.try_lock().is_err());
            let installed = self.serving.get().unwrap();
            assert!(!installed.catalog_snapshot().id_index.contains_key("marker"));
            let desired = self.desired.lock().unwrap().take().unwrap();
            let rows = desired.catalog_snapshot();
            let marker = &rows.models[rows.id_index["marker"]];
            let live = self.strategies.get().unwrap();
            let staged = Admission::default();
            staged.admit(live, &rows, marker).unwrap();
            staged.finalize(live, &rows).unwrap();
            *installed.catalog.write().unwrap() = rows;
            ReconcileOutcome::default()
        })
    }
}

fn server_with_sync(initial: Option<ProxyRouter>, desired: ProxyRouter) -> Arc<ServerState> {
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    if let Some(router) = initial {
        assert!(shared.router.install(router));
    }
    let adapter = Arc::new(CatalogSync {
        serving: Arc::clone(&shared.router),
        gate: shared.model_reconcile_lock.clone(),
        strategies: Arc::clone(&shared.strategies),
        desired: Mutex::new(Some(desired)),
    });
    shared.model_sync.deployment_sync = Arc::<CatalogSync>::clone(&adapter);
    shared.model_sync.eviction = adapter;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn first_model_installs_the_serving_router() {
    let entries = serde_json::from_str(r#"[{"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"first","db_model":true}}]"#).unwrap();
    let state = server_with_sync(None, router_over(&empty_config(), entries));
    start(&state).await.unwrap();
    let (mut reload, before) = SyncReload::prepare(&state.shared, None);
    assert!(before.is_none());
    let outcome = reload.reload_after_write().await;
    assert_eq!(
        outcome.live_after,
        Some(BTreeSet::from(["first".to_owned()]))
    );
    let installed = state.shared.router.get().unwrap();
    assert!(installed.catalog_snapshot().model_names.contains("fast"));
}

fn quality_router(tier: u8) -> ProxyRouter {
    let rows = r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/quality_router","quality_router_config":{"available_models":["fast","strong"],"complexity_to_quality":{"SIMPLE":1,"MEDIUM":1,"COMPLEX":2,"REASONING":2},"default_model":"strong"}},"model_info":{"id":"marker","db_model":true}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"cheap","db_model":true,"litellm_routing_preferences":{"quality_tier":TIER}}},
        {"model_name":"strong","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"big","db_model":true,"litellm_routing_preferences":{"quality_tier":2}}}
    ]"#.replace("TIER", &tier.to_string());
    let models = serde_json::from_str(&rows).unwrap();
    router_over(&empty_config(), models)
}

fn selected(state: &ServerState) -> String {
    let strategies = strategy_snapshot(state).unwrap();
    let smart = &strategies.quality.entries["smart"][0].strategy;
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let route = smart
        .pre_route(Some(&messages), &mut None)
        .unwrap()
        .unwrap();
    route.model
}

#[tokio::test]
async fn patched_preference_changes_the_next_selection() {
    let state = server_with_sync(Some(quality_router(1)), quality_router(3));
    start(&state).await.unwrap();
    assert_eq!(selected(&state), "fast");
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let repo = repository(&stores, &state.config);
    let (mut reload, before) = SyncReload::prepare(&state.shared, Some(&repo));
    let outcome = reload.reload_after_write().await;
    let previous = live_model_ids_snapshot(before.as_ref());
    assert_eq!(
        previous,
        BTreeSet::from(["cheap".to_owned(), "big".to_owned(), "marker".to_owned()])
    );
    assert_eq!(outcome.live_after, Some(previous));
    assert_eq!(selected(&state), "strong");
}

// a config marker and a database marker that share one model_name under different tags
fn shared_name_router(tier: u8) -> ProxyRouter {
    let rows = r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/quality_router","tags":["config"],"quality_router_config":{"available_models":["fast","strong"],"complexity_to_quality":{"SIMPLE":1,"MEDIUM":1,"COMPLEX":2,"REASONING":2},"default_model":"strong"}},"model_info":{"id":"config-marker"}},
        {"model_name":"smart","litellm_params":{"model":"auto_router/quality_router","tags":["db"],"quality_router_config":{"available_models":["fast","strong"],"complexity_to_quality":{"SIMPLE":1,"MEDIUM":1,"COMPLEX":2,"REASONING":2},"default_model":"strong"}},"model_info":{"id":"marker","db_model":true}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"cheap","db_model":true,"litellm_routing_preferences":{"quality_tier":TIER}}},
        {"model_name":"strong","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"big","db_model":true,"litellm_routing_preferences":{"quality_tier":2}}}
    ]"#.replace("TIER", &tier.to_string());
    let models = serde_json::from_str(&rows).unwrap();
    router_over(&empty_config(), models)
}

#[tokio::test]
async fn patch_keeps_a_config_router_that_shares_a_database_routers_name() {
    let state = server_with_sync(Some(shared_name_router(1)), shared_name_router(3));
    start(&state).await.unwrap();
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let repo = repository(&stores, &state.config);
    let (mut reload, _before) = SyncReload::prepare(&state.shared, Some(&repo));
    reload.reload_after_write().await;
    let strategies = strategy_snapshot(&state).unwrap();
    let tagged = &strategies.quality.entries["smart"];
    assert_eq!(tagged.len(), 2);
    let config = tagged
        .iter()
        .find(|row| row.tags == ["config"])
        .expect("the config router survives the reload");
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let route = config
        .strategy
        .pre_route(Some(&messages), &mut None)
        .unwrap()
        .unwrap();
    assert_eq!(route.model, "fast");
}
