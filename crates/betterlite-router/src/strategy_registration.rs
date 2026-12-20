pub mod complexity;
pub mod construct;
pub mod declarations;
pub mod error;
pub mod registry;
mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;

use crate::bandit_math::sampler::QualitySampler;
use crate::capability_classifier::call::CapabilityCompletion;
use crate::llm_classifier::call::ClassifierCompletion;
use crate::semantic_router::service::RouteEmbedder;

use self::complexity::ComplexityStrategy;
use self::construct::{Built, adaptive, build};
use self::declarations::{CatalogFacts, Marker, MarkerDeployment};
use self::error::RegistrationError;
use self::registry::{AdaptiveEntry, Registries, Retired, StrategyKey};

// the outside dependencies the strategies are built over; a classifier kind with no completion is refused
pub struct Ports<E>
where
    E: RouteEmbedder + 'static,
{
    pub embedder: Arc<E>,
    pub classifier: Option<Arc<dyn ClassifierCompletion>>,
    pub capability: Option<Arc<dyn CapabilityCompletion>>,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sampler: fn() -> QualitySampler,
}

// the router's four strategy registries: readers load the published set, writers build the next one beside it
pub struct StrategyRegistration<E>
where
    E: RouteEmbedder + 'static,
{
    pub ports: Ports<E>,
    pub published: ArcSwap<Registries<E>>,
    pub writes: Mutex<()>,
}

// the deployment a write replaces: its litellm_params.model and its slot
pub struct Release<'release> {
    pub model: &'release str,
    pub key: &'release StrategyKey,
}

impl<E> StrategyRegistration<E>
where
    E: RouteEmbedder + 'static,
{
    // add_deployment, or upsert_deployment's release and re-add; a failed build keeps the published set
    pub fn upsert(
        &self,
        previous: Option<&Release<'_>>,
        deployment: &MarkerDeployment,
        facts: &CatalogFacts,
    ) -> Result<Retired, RegistrationError> {
        let writer = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = Registries::clone(&self.published.load_full());
        let retired = previous.map_or_else(Retired::default, |release| {
            next.release(release.model, release.key)
        });
        let key = &deployment.key;
        match build(&self.ports, deployment, facts)? {
            Built::Semantic(entry) => next.semantic.insert(key, Arc::new(entry), "Auto-router")?,
            Built::Complexity(strategy) => {
                next.deployment_affinity |= strategy.deployment_pin;
                next.complexity
                    .insert(key, Arc::new(strategy), "Complexity-router")?;
            }
            Built::Quality(router) => {
                next.quality
                    .insert(key, Arc::new(router), "Quality-router")?
            }
            // set_model_list builds adaptive routers once the whole model_list is visible
            Built::Deferred => {}
        }
        self.published.store(Arc::new(next));
        drop(writer);
        Ok(retired)
    }

    // delete_deployment's strategy release
    pub fn release(&self, release: &Release<'_>) -> Retired {
        let writer = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = Registries::clone(&self.published.load_full());
        let retired = next.release(release.model, release.key);
        self.published.store(Arc::new(next));
        drop(writer);
        retired
    }

    // _finalize_adaptive_router_if_configured: idempotent, so a slot already built keeps its learned state
    pub fn finalize_adaptive(
        &self,
        deployments: &[MarkerDeployment],
        facts: &CatalogFacts,
    ) -> Result<(), RegistrationError> {
        let writer = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = Registries::clone(&self.published.load_full());
        for deployment in deployments {
            let Marker::Adaptive(config) = &deployment.marker else {
                continue;
            };
            if next.adaptive.contains(&deployment.key) {
                continue;
            }
            let selection = adaptive(&self.ports, deployment, config.as_ref(), facts)?;
            let entry = AdaptiveEntry::Standalone(Mutex::new(selection));
            next.adaptive
                .insert(&deployment.key, Arc::new(entry), "Adaptive-router")?;
        }
        let joined = adaptive_complexity(&next);
        for (key, strategy) in joined {
            let entry = AdaptiveEntry::Complexity(strategy);
            next.adaptive
                .insert(&key, Arc::new(entry), "Adaptive-router")?;
        }
        self.published.store(Arc::new(next));
        drop(writer);
        Ok(())
    }
}

// the complexity routers configured with adaptive that no adaptive slot holds yet
fn adaptive_complexity<E>(registries: &Registries<E>) -> Vec<(StrategyKey, Arc<ComplexityStrategy>)>
where
    E: RouteEmbedder + 'static,
{
    let mut joined = Vec::new();
    for (model_name, tagged) in &registries.complexity.entries {
        for entry in tagged.iter().filter(|entry| entry.strategy.adaptive) {
            let key = StrategyKey {
                model_name: model_name.clone(),
                tags: entry.tags.clone(),
            };
            if !registries.adaptive.contains(&key) {
                joined.push((key, Arc::clone(&entry.strategy)));
            }
        }
    }
    joined
}
