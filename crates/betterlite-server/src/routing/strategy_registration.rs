pub mod catalog;
pub mod pending_classifier;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use arc_swap::ArcSwap;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::load::cells_snapshot;
use betterlite_router::bandit_math::sampler::QualitySampler;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::routing_plugins::TierPlugins;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::declarations::{Declarations, Marker};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, Registries, StrategyKey};
use betterlite_router::strategy_registration::{Ports, StrategyRegistration};
use betterlite_router_ports::classifier_ports::RouterClassifier;
use rand::make_rng;
use rand::rngs::StdRng;
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use self::catalog::startup_declarations;
use self::pending_classifier::pending_classifier;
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
    // A replacement may reuse the same name and tags, but has its own _state_loaded flag.
    loaded: AsyncMutex<BTreeMap<StrategyKey, Weak<AdaptiveEntry>>>,
}

impl LiveStrategies {
    // proxy_startup_event's load_state_from_db pass, and the flusher's lazy load for routers registered later
    pub async fn load_persisted(&self) -> Result<(), AdaptivePersistenceError> {
        let Some(state) = self.state.upgrade() else {
            return Ok(());
        };
        let mut loaded = self.loaded.lock().await;
        let published = self.registration.published.load_full();
        loaded.retain(|key, _entry| published.adaptive.contains(key));
        // plain loops: an adapter closure held across the await makes the server future fail Send
        for (model_name, tagged) in &published.adaptive.entries {
            for entry in tagged {
                let key = StrategyKey {
                    model_name: model_name.clone(),
                    tags: entry.tags.clone(),
                };
                self.load_entry(&state, &mut loaded, key, &entry.strategy)
                    .await?;
            }
        }
        drop(loaded);
        Ok(())
    }

    // one adaptive router's persisted cells, adopted the first time its slot is seen
    async fn load_entry(
        &self,
        state: &Arc<ServerState>,
        loaded: &mut BTreeMap<StrategyKey, Weak<AdaptiveEntry>>,
        key: StrategyKey,
        strategy: &Arc<AdaptiveEntry>,
    ) -> Result<(), AdaptivePersistenceError> {
        let current = Arc::downgrade(strategy);
        if loaded
            .get(&key)
            .is_some_and(|entry| Weak::ptr_eq(entry, &current))
        {
            return Ok(());
        }
        let sampler = (self.registration.ports.sampler)();
        let Some(parts) = strategy.persistence_parts(sampler) else {
            return Ok(());
        };
        if let Some(service) = state.adaptive_persistence.service(state, parts).await? {
            strategy.adopt_cells(&cells_snapshot(&service));
        }
        loaded.insert(key, current);
        Ok(())
    }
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
        loaded: AsyncMutex::new(BTreeMap::new()),
    }
}

// The first database sync runs before the strategy slot is set, so its additions are already in the catalog.
pub async fn start(state: &Arc<ServerState>) -> Result<(), ServerError> {
    let live = Arc::new(live_strategies(state));
    if let Some(declared) = startup_declarations(state)? {
        register_configured(&live.registration, &declared)
            .map_err(|source| ServerError::StrategyRegistration(Box::new(source)))?;
    }
    live.load_persisted()
        .await
        .map_err(|source| ServerError::AdaptivePersistence(Box::new(source)))?;
    if state.shared.strategies.set(live).is_err() {
        tracing::warn!(
            "the strategy registration slot is already set; this start's registration was not kept"
        );
    }
    Ok(())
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
pub fn register_configured<E>(
    registration: &StrategyRegistration<E>,
    declared: &Declarations,
) -> Result<(), RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    for deployment in &declared.markers {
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
        drop(registration.upsert(None, deployment, &declared.facts)?);
    }
    registration.finalize_adaptive(&declared.markers, &declared.facts)
}
