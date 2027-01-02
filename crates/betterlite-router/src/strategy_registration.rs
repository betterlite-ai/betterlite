pub mod complexity;
mod construct;
pub mod declarations;
pub mod error;
pub mod registry;
mod tests;

use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;

use crate::bandit_math::sampler::QualitySampler;
use crate::capability_classifier::call::CapabilityCompletion;
use crate::llm_classifier::call::ClassifierCompletion;
use crate::routing_plugins::TierPlugins;
use crate::semantic_router::service::RouteEmbedder;

use self::complexity::gateway::GatewayClassifiers;
use self::construct::{adaptive, quality, semantic};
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
    // the llm_v2 and jev classifiers the gateway builds; without it those two kinds are refused
    pub gateway: Option<Arc<dyn GatewayClassifiers>>,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub sampler: fn() -> QualitySampler,
    pub plugins: BTreeMap<StrategyKey, TierPlugins>,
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
        let name = &key.model_name;
        match &deployment.marker {
            Marker::Semantic(declared) => {
                let entry = semantic(&self.ports, declared)?;
                next.semantic.insert(key, Arc::new(entry), "Auto-router")?;
            }
            Marker::Complexity(declared) => {
                let strategy = complexity::build(&self.ports, key, declared, facts)?;
                next.deployment_affinity |= strategy.sessions.uses_deployment_pin();
                next.complexity
                    .insert(key, Arc::new(strategy), "Complexity-router")?;
            }
            Marker::Quality(declared) => {
                let router = quality(name, declared, facts)?;
                next.quality
                    .insert(key, Arc::new(router), "Quality-router")?;
            }
            Marker::Adaptive(_) => {}
        }
        // Replacements have the whole catalog already, so the adaptive pass must succeed before publishing.
        if previous.is_some() {
            self.finish(&mut next, slice::from_ref(deployment), facts)?;
        }
        self.published.store(Arc::new(next));
        drop(writer);
        Ok(retired)
    }

    // delete_deployment's strategy release
    #[must_use]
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
        self.finish(&mut next, deployments, facts)?;
        self.published.store(Arc::new(next));
        drop(writer);
        Ok(())
    }

    fn finish(
        &self,
        next: &mut Registries<E>,
        deployments: &[MarkerDeployment],
        facts: &CatalogFacts,
    ) -> Result<(), RegistrationError> {
        for deployment in deployments {
            let Marker::Adaptive(config) = &deployment.marker else {
                continue;
            };
            if next.adaptive.contains(&deployment.key) {
                continue;
            }
            let selection = adaptive(&self.ports, deployment, config.as_ref(), facts)?;
            let entry = AdaptiveEntry::Standalone(Box::new(Mutex::new(selection)));
            next.adaptive
                .insert(&deployment.key, Arc::new(entry), "Adaptive-router")?;
        }
        for entry in next.complexity.entries.values().flatten() {
            if entry.strategy.adaptive.is_none() {
                continue;
            }
            let key = StrategyKey {
                model_name: entry.strategy.model_name.clone(),
                tags: entry.tags.clone(),
            };
            if next.adaptive.contains(&key) {
                continue;
            }
            let joined = AdaptiveEntry::Complexity(Arc::clone(&entry.strategy));
            next.adaptive
                .insert(&key, Arc::new(joined), "Adaptive-router")?;
        }
        Ok(())
    }
}
