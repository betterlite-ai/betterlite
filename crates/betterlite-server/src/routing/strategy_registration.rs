pub mod catalog;
pub mod pending_classifier;
mod persistence;
mod tests;

use std::collections::BTreeMap;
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
use betterlite_router::strategy_registration::declarations::{Declarations, Marker};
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

fn live_strategies(state: &Arc<ServerState>) -> LiveStrategies {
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
        tasks: state
            .audit_sink
            .parts
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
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
    let live = tasks
        .spawn_blocking(move || dispatcher::with_default(&dispatch, || install(&owned)))
        .await
        .map_err(CatalogError::from)??;
    live.load_persisted()
        .await
        .map_err(|source| ServerError::AdaptivePersistence(Box::new(source)))
}

fn install(state: &Arc<ServerState>) -> Result<Arc<LiveStrategies>, ServerError> {
    let _reconcile = state.shared.model_reconcile_lock.blocking_lock();
    let router = state.shared.router.get();
    // Direct row writes also use the registry lock, including the final catalog swap.
    let _writer = router.as_ref().map(|installed| {
        installed
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    });
    let live = Arc::new(live_strategies(state));
    if let Some(declared) = startup_declarations(state)? {
        let snapshot = router
            .as_ref()
            .map(|installed| installed.catalog_snapshot());
        let rejected = register_configured(&live.registration, &declared, snapshot.as_deref())
            .map_err(|source| ServerError::StrategyRegistration(Box::new(source)))?;
        if !rejected.is_empty() {
            remove_rejected(state, &rejected);
        }
    }
    if state.shared.strategies.set(Arc::clone(&live)).is_err() {
        tracing::warn!(
            "the strategy registration slot is already set; this start's registration was not kept"
        );
    }
    Ok(live)
}

fn remove_rejected(state: &ServerState, rejected: &[String]) {
    let Some(router) = state.shared.router.get() else {
        return;
    };
    let mut catalog = (*router.catalog_snapshot()).clone();
    for id in rejected {
        if let Some(index) = catalog.id_index.get(id).copied() {
            catalog.remove(id, index);
            state.shared.router.budgets.released(id);
            router.discovery.delete(id);
        }
    }
    *router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(catalog);
    router.group_info.clear();
    router.access_groups.clear();
    router.live_snapshot().clear_caches();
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

// the startup strategy pass; a router whose classifier cannot call its model stays unregistered and answers as before
fn register_configured<E>(
    registration: &StrategyRegistration<E>,
    declared: &Declarations,
    catalog: Option<&DeploymentCatalog>,
) -> Result<Vec<String>, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let mut rows = catalog
        .into_iter()
        .flat_map(|value| &value.models)
        .filter(|spec| strategy_model(spec).is_some());
    let mut rejected = Vec::new();
    for deployment in &declared.markers {
        let row = rows.next();
        if let Marker::Complexity(complexity) = &deployment.marker
            && let Some(kind) = pending_classifier(complexity)
        {
            tracing::warn!(
                model_name = %deployment.key.model_name,
                classifier_type = %kind.name(),
                "complexity router not registered: its classifier has no production completion yet"
            );
            continue;
        }
        if let Err(error) = registration.upsert(None, deployment, &declared.facts) {
            let Some(id) = row
                .filter(|spec| spec.model_info.get("db_model") == Some(&Json::Bool(true)))
                .and_then(DeploymentSpec::id)
            else {
                return Err(error);
            };
            tracing::warn!(%error, id, "dropping invalid database router");
            rejected.push(id.to_owned());
        }
    }
    registration.finalize_adaptive(&declared.markers, &declared.facts)?;
    Ok(rejected)
}
