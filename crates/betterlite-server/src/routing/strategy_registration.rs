pub mod catalog;
pub mod pending_classifier;
mod persistence;
mod tests;

use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use arc_swap::ArcSwap;
use betterlite_models::decisions::Json;
use betterlite_router::bandit_math::sampler::QualitySampler;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::routing_plugins::TierPlugins;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::declarations::{
    Declarations, Marker, MarkerDeployment,
};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::{Registries, StrategyKey};
use betterlite_router::strategy_registration::{Ports, StrategyRegistration};
use betterlite_router_ports::classifier_ports::RouterClassifier;
use rand::make_rng;
use rand::rngs::StdRng;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;
use tracing::dispatcher;

use self::catalog::{CatalogError, startup_declarations, strategy_model};
use self::pending_classifier::pending_classifier;
use self::persistence::Persistence;
use crate::app::inference::router_calls::classifier::SlotClassifierRouter;
use crate::app::inference::router_calls::route_embedder::RouterRouteEmbedder;
use crate::routing::routing_value_store::wall_clock;
use crate::server::ServerError;
use crate::state::ServerState;

// the one router's strategy registries; the state is weak because Shared holds this registration
pub struct LiveStrategies {
    pub registration: StrategyRegistration<RouterRouteEmbedder>,
    state: Weak<ServerState>,
    runtime: Handle,
    tasks: TaskTracker,
    persistence: Persistence,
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
                clock: wall_clock(),
                // LiteLLM's AdaptiveRouter draws from the random module, which the OS seeds
                sampler: || QualitySampler::Beta(Box::new(make_rng::<StdRng>())),
                plugins: tier_plugins(state),
            },
            published: ArcSwap::from_pointee(Registries::default()),
            writes: Mutex::new(()),
        },
        state: Arc::downgrade(state),
        runtime: Handle::current(),
        tasks,
        persistence: Persistence::default(),
    }
}

// Publish under the reconciliation lock, then let edits join the first persistence pass.
pub async fn start(state: &Arc<ServerState>) -> Result<(), ServerError> {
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
    let live = tasks
        .spawn_blocking(move || dispatcher::with_default(&dispatch, || install(&owned, tracker)))
        .await
        .map_err(CatalogError::from)??;
    live.load_persisted()
        .await
        .map_err(|source| ServerError::AdaptivePersistence(Box::new(source)))
}

fn install(
    state: &Arc<ServerState>,
    tasks: TaskTracker,
) -> Result<Arc<LiveStrategies>, ServerError> {
    let _reconcile = state.shared.model_reconcile_lock.blocking_lock();
    let router = state.shared.router.get();
    // Direct row writes also use the registry lock, including the final catalog swap.
    let _writer = router.as_ref().map(|installed| {
        installed
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    });
    let live = Arc::new(live_strategies(state, tasks));
    let mut remaining = startup_declarations(state)?;
    let mut retry = false;
    while let Some(declared) = remaining {
        let snapshot = router
            .as_ref()
            .map(|installed| installed.catalog_snapshot());
        let mut rejected = BTreeMap::new();
        register_configured(
            &live.registration,
            &declared,
            snapshot.as_deref(),
            retry,
            &mut rejected,
        )
        .map_err(|source| ServerError::StrategyRegistration(Box::new(source)))?;
        if rejected.is_empty() {
            break;
        }
        remaining = surviving_declarations(state, &live, &rejected)?;
        retry = true;
    }
    if state.shared.strategies.set(Arc::clone(&live)).is_err() {
        tracing::warn!(
            "the strategy registration slot is already set; this start's registration was not kept"
        );
    }
    Ok(live)
}

fn surviving_declarations(
    state: &ServerState,
    live: &LiveStrategies,
    rejected: &BTreeMap<usize, String>,
) -> Result<Option<Declarations>, CatalogError> {
    let Some(router) = state.shared.router.get() else {
        return Ok(None);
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
    startup_declarations(state)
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

fn pending(deployment: &MarkerDeployment) -> bool {
    if let Marker::Complexity(complexity) = &deployment.marker
        && let Some(kind) = pending_classifier(complexity)
    {
        tracing::warn!(
            model_name = %deployment.key.model_name,
            classifier_type = %kind.name(),
            "complexity router not registered: its classifier has no production completion yet"
        );
        return true;
    }
    false
}

fn register_configured<E>(
    registration: &StrategyRegistration<E>,
    declared: &Declarations,
    catalog: Option<&DeploymentCatalog>,
    retry: bool,
    rejected: &mut BTreeMap<usize, String>,
) -> Result<(), RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let mut rows = catalog
        .into_iter()
        .flat_map(|value| &value.models)
        .enumerate()
        .filter(|(_, spec)| strategy_model(spec).is_some());
    // Dedicated entries take precedence over complexity companions. Isolate each deferred failure by row.
    let (dedicated, others): (Vec<_>, Vec<_>) = declared
        .markers
        .iter()
        .map(|deployment| (deployment, rows.next()))
        .partition(|(deployment, _)| matches!(deployment.marker, Marker::Adaptive(_)));
    let mut failures = Vec::new();
    for (deployment, row) in dedicated.into_iter().chain(others) {
        if (retry && matches!(deployment.marker, Marker::Semantic(_))) || pending(deployment) {
            continue;
        }
        let result = if matches!(deployment.marker, Marker::Adaptive(_)) {
            registration.finalize_adaptive(slice::from_ref(deployment), &declared.facts)
        } else {
            registration
                .upsert(None, deployment, &declared.facts)
                .map(drop)
        };
        if let Err(error) = result {
            failures.push((row, error));
        }
    }
    record_failures(failures, rejected)?;
    if rejected.is_empty() {
        registration.finalize_adaptive(&declared.markers, &declared.facts)?;
    }
    Ok(())
}

type FailedRow<'row> = (Option<(usize, &'row DeploymentSpec)>, RegistrationError);

fn record_failures(
    failures: Vec<FailedRow<'_>>,
    rejected: &mut BTreeMap<usize, String>,
) -> Result<(), RegistrationError> {
    // Quality indexes read every matching row. Retry those errors once the other invalid rows are gone.
    let rebuild = failures
        .iter()
        .any(|(_, error)| !matches!(error, RegistrationError::Quality(_)));
    for (row, error) in failures {
        if rebuild && matches!(error, RegistrationError::Quality(_)) {
            continue;
        }
        let Some((index, id)) = row
            .filter(|(_, spec)| spec.model_info.get("db_model") == Some(&Json::Bool(true)))
            .and_then(|(index, spec)| spec.id().map(|id| (index, id)))
        else {
            return Err(error);
        };
        tracing::warn!(%error, id, "dropping invalid database router");
        rejected.insert(index, id.to_owned());
    }
    Ok(())
}
