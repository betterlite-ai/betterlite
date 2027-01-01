mod adaptive;
pub mod catalog;
mod deferral;
pub mod gateway_classifiers;
mod participation;
mod persistence;
mod startup;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use betterlite_router::adaptive_feedback::AdaptiveFeedback;
use betterlite_router::bandit_math::sampler::QualitySampler;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::routing_plugins::TierPlugins;
use betterlite_router::strategy_registration::registry::{Registries, StrategyKey};
use betterlite_router::strategy_registration::{Ports, StrategyRegistration};
use betterlite_router_ports::classifier_ports::RouterClassifier;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rand::make_rng;
use rand::rngs::StdRng;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;
use tracing::dispatcher;

use self::catalog::CatalogError;
use self::gateway_classifiers::ServerClassifiers;
use self::persistence::{Installed, Persistence};
use super::automatic_router_pipeline::resources::Slots;
use crate::app::inference::router_calls::classifier::SlotClassifierRouter;
use crate::app::inference::router_calls::route_embedder::RouterRouteEmbedder;
use crate::routing::deployment_affinity::router_inputs;
use crate::routing::routing_value_store::wall_clock;
use crate::server::ServerError;
use crate::state::ServerState;
use betterlite_router::affinity_claims::AffinityClaims;
use betterlite_router::llm_classifier::call::ClassifierCompletion;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreError, local_store};

// get_secret_str has no bound in LiteLLM; here registration holds the reconcile lock while it waits
const SECRET_WAIT: Duration = Duration::from_secs(30);

pub(super) struct AdaptiveObservations {
    pub feedback: Arc<Mutex<AdaptiveFeedback>>,
    pub service: Installed,
}

// the one router's strategy registries; the state is weak because Shared holds this registration
pub struct LiveStrategies {
    pub(crate) registration: StrategyRegistration<RouterRouteEmbedder>,
    pub(super) state: Weak<ServerState>,
    secrets: LiveSecrets,
    runtime: Handle,
    tasks: TaskTracker,
    persistence: Persistence,
    pub(super) resources: Mutex<Slots>,
    pub(crate) bindings: Result<RoutingValueStore, StoreError>,
    pub(crate) claims: Option<AffinityClaims>,
}

pub async fn catalog_work<F, T>(live: Option<&LiveStrategies>, work: F) -> Result<T, CatalogError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let dispatch = dispatcher::get_default(Clone::clone);
    let task = move || dispatcher::with_default(&dispatch, work);
    let worker = match live {
        Some(installed) => installed.tasks.spawn_blocking_on(task, &installed.runtime),
        // Initial database sync can precede installation of the server's strategy slot.
        None => TaskTracker::new().spawn_blocking(task),
    };
    worker.await.map_err(CatalogError::Worker)
}

#[must_use]
pub fn strategy_snapshot(state: &ServerState) -> Option<Arc<Registries<RouterRouteEmbedder>>> {
    state
        .shared
        .strategies
        .get()
        .map(|live| live.registration.published.load_full())
}

fn live_strategies(state: &Arc<ServerState>, tasks: TaskTracker) -> LiveStrategies {
    let classifier = Arc::new(RouterClassifier {
        router: Arc::new(SlotClassifierRouter {
            state: Arc::downgrade(state),
        }),
    });
    LiveStrategies {
        registration: StrategyRegistration {
            ports: Ports {
                embedder: Arc::new(RouterRouteEmbedder {
                    state: Arc::downgrade(state),
                }),
                classifier: Some(Arc::<RouterClassifier>::clone(&classifier)),
                capability: Some(classifier),
                gateway: Some(Arc::new(ServerClassifiers {
                    state: Arc::downgrade(state),
                })),
                clock: wall_clock(),
                // LiteLLM's AdaptiveRouter draws from the random module, which the OS seeds
                sampler: || QualitySampler::Beta(Box::new(make_rng::<StdRng>())),
                plugins: tier_plugins(state),
            },
            published: ArcSwap::from_pointee(Registries::default()),
            writes: Mutex::new(()),
        },
        state: Arc::downgrade(state),
        secrets: state.shared.live_secrets.clone(),
        runtime: Handle::current(),
        tasks,
        persistence: Persistence::default(),
        resources: Mutex::default(),
        bindings: local_store(&state.config.sections.local_ttl_cache, wall_clock()),
        claims: router_inputs(&state.config).map(|inputs| inputs.claims),
    }
}

// Publish under the reconciliation lock, then let edits join the first persistence pass.
pub async fn start(state: &Arc<ServerState>) -> Result<(), ServerError> {
    install_with_classifier(state, None)
        .await?
        .load_persisted()
        .await
        .map_err(|source| ServerError::AdaptivePersistence(Box::new(source)))
}

pub async fn install_with_classifier(
    state: &Arc<ServerState>,
    classifier: Option<Arc<dyn ClassifierCompletion>>,
) -> Result<Arc<LiveStrategies>, ServerError> {
    let owned = Arc::clone(state);
    let tasks = state
        .audit_sink
        .parts
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let dispatch = dispatcher::get_default(Clone::clone);
    let tracker = tasks.clone();
    tasks
        .spawn_blocking(move || {
            dispatcher::with_default(&dispatch, || install(&owned, tracker, classifier))
        })
        .await
        .map_err(CatalogError::from)?
}

fn install(
    state: &Arc<ServerState>,
    tasks: TaskTracker,
    classifier: Option<Arc<dyn ClassifierCompletion>>,
) -> Result<Arc<LiveStrategies>, ServerError> {
    let _reconcile = state.shared.model_reconcile_lock.blocking_lock();
    let router = state.shared.router.get();
    let mut strategies = live_strategies(state, tasks);
    if classifier.is_some() {
        strategies.registration.ports.classifier = classifier;
    }
    let live = Arc::new(strategies);
    let mut origin: Vec<usize> = (0..router
        .as_ref()
        .map_or(0, |installed| installed.catalog_snapshot().models.len()))
        .collect();
    loop {
        let snapshot = router
            .as_ref()
            .map(|installed| installed.catalog_snapshot());
        let rejected = startup::register(&live, &state.config, snapshot.as_deref(), &origin)?;
        if rejected.is_empty() {
            break;
        }
        origin = origin
            .into_iter()
            .enumerate()
            .filter_map(|(index, label)| (!rejected.contains_key(&index)).then_some(label))
            .collect();
        remove_rejected(state, &live, &rejected);
    }
    if state.shared.strategies.set(Arc::clone(&live)).is_err() {
        tracing::warn!(
            "the strategy registration slot is already set; this start's registration was not kept"
        );
    }
    Ok(live)
}

fn remove_rejected(state: &ServerState, live: &LiveStrategies, rejected: &BTreeMap<usize, String>) {
    let Some(router) = state.shared.router.get() else {
        return;
    };
    let mut catalog = (*router.catalog_snapshot()).clone();
    for (index, id) in rejected.iter().rev() {
        catalog.remove(id, *index);
        state.shared.router.budgets.released(id);
        router.discovery.delete(id);
    }
    *router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(catalog);
    router.group_info.clear();
    router.access_groups.clear();
    router.live_snapshot().clear_caches();
    // Only semantic routers are independent of catalog prices and preferences. Keep their running indexes.
    let mut clean = Registries::default();
    clean
        .semantic
        .clone_from(&live.registration.published.load().semantic);
    live.registration.published.store(Arc::new(clean));
}

// each complexity router's own plugins under its slot: the name and tags of the catalog deployment with that id
fn tier_plugins(state: &ServerState) -> BTreeMap<StrategyKey, TierPlugins> {
    let mut plugins = BTreeMap::new();
    let Some(router) = state.shared.router.get() else {
        return plugins;
    };
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    for (id, own) in &router.tier_plugins {
        // startup keys the plugins by the ids it pinned, so a miss is a deployment the catalog did not build
        let Ok(Some(deployment)) = queries.lookup.get_deployment(id) else {
            continue;
        };
        let key = StrategyKey {
            model_name: deployment.model_name.clone(),
            tags: deployment_tags(&deployment.to_json()),
        };
        plugins.insert(key, own.clone());
    }
    plugins
}
