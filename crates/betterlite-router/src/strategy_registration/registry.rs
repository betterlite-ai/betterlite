use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio_util::task::TaskTracker;

use super::complexity::ComplexityStrategy;
use super::error::RegistrationError;
use crate::adaptive_selection::AdaptiveSelection;
use crate::quality_router::QualityRouter;
use crate::semantic_router::service::{AutoRouter, RouteEmbedder};
use crate::strategy_router_kind::AUTO_ROUTER_MODEL_PREFIX;

// a registry slot: the model_name and the ordered tags, so [a, b] and [b, a] are two slots
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct StrategyKey {
    pub model_name: String,
    pub tags: Vec<String>,
}

pub struct Tagged<S> {
    pub tags: Vec<String>,
    pub strategy: Arc<S>,
}

// one model_name's strategies in registration order, as LiteLLM's TaggedPreRoutingStrategy lists hold them
pub struct Registry<S> {
    pub entries: BTreeMap<String, Vec<Tagged<S>>>,
}

pub struct SemanticEntry<E>
where
    E: RouteEmbedder + 'static,
{
    pub router: AutoRouter<E>,
    // the router's own tracker, so its index build retires with it
    pub tasks: TaskTracker,
}

// a complexity router configured with adaptive shares its own entry with the adaptive registry
pub enum AdaptiveEntry {
    Standalone(Box<Mutex<AdaptiveSelection>>),
    Complexity(Arc<ComplexityStrategy>),
}

pub struct Registries<E>
where
    E: RouteEmbedder + 'static,
{
    pub semantic: Registry<SemanticEntry<E>>,
    pub complexity: Registry<ComplexityStrategy>,
    pub quality: Registry<QualityRouter>,
    pub adaptive: Registry<AdaptiveEntry>,
    // _ensure_deployment_affinity_callback stays installed once a router asked for it
    pub deployment_affinity: bool,
}

// the background work of the strategies a write released
#[derive(Debug, Default)]
pub struct Retired {
    pub tasks: Vec<TaskTracker>,
}

impl Retired {
    pub async fn drained(self) {
        for tracker in self.tasks {
            tracker.close();
            tracker.wait().await;
        }
    }
}

impl<S> Clone for Tagged<S> {
    fn clone(&self) -> Self {
        Self {
            tags: self.tags.clone(),
            strategy: Arc::clone(&self.strategy),
        }
    }
}

impl<S> Clone for Registry<S> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
        }
    }
}

impl<S> Default for Registry<S> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}

impl<E> Clone for Registries<E>
where
    E: RouteEmbedder + 'static,
{
    fn clone(&self) -> Self {
        Self {
            semantic: self.semantic.clone(),
            complexity: self.complexity.clone(),
            quality: self.quality.clone(),
            adaptive: self.adaptive.clone(),
            deployment_affinity: self.deployment_affinity,
        }
    }
}

impl<E> Default for Registries<E>
where
    E: RouteEmbedder + 'static,
{
    fn default() -> Self {
        Self {
            semantic: Registry::default(),
            complexity: Registry::default(),
            quality: Registry::default(),
            adaptive: Registry::default(),
            deployment_affinity: false,
        }
    }
}

impl<S> Registry<S> {
    #[must_use]
    pub fn contains(&self, key: &StrategyKey) -> bool {
        self.entries
            .get(&key.model_name)
            .is_some_and(|tagged| tagged.iter().any(|entry| entry.tags == key.tags))
    }

    // _register_pre_routing_strategy: a repeat of the same slot is a misconfiguration
    pub(super) fn insert(
        &mut self,
        key: &StrategyKey,
        strategy: Arc<S>,
        label: &'static str,
    ) -> Result<(), RegistrationError> {
        if self.contains(key) {
            return Err(RegistrationError::Duplicate {
                label,
                model_name: key.model_name.clone(),
                tags: key.tags.clone(),
            });
        }
        self.entries
            .entry(key.model_name.clone())
            .or_default()
            .push(Tagged {
                tags: key.tags.clone(),
                strategy,
            });
        Ok(())
    }

    // _unregister_pre_routing_strategy: only the exact slot goes, and an emptied name goes with it
    pub(super) fn remove(&mut self, key: &StrategyKey) -> Option<Arc<S>> {
        let tagged = self.entries.get_mut(&key.model_name)?;
        let position = tagged.iter().position(|entry| entry.tags == key.tags)?;
        let removed = tagged.remove(position);
        if tagged.is_empty() {
            self.entries.remove(&key.model_name);
        }
        Some(removed.strategy)
    }
}

impl<E> Registries<E>
where
    E: RouteEmbedder + 'static,
{
    // _unregister_pre_routing_strategy_for_deployment: every registry, and never for a regular deployment
    pub(super) fn release(&mut self, model: &str, key: &StrategyKey) -> Retired {
        let mut retired = Retired::default();
        if !model.starts_with(AUTO_ROUTER_MODEL_PREFIX) {
            return retired;
        }
        if let Some(semantic) = self.semantic.remove(key) {
            retired.tasks.push(semantic.tasks.clone());
        }
        let _complexity = self.complexity.remove(key);
        let _quality = self.quality.remove(key);
        let _adaptive = self.adaptive.remove(key);
        retired
    }
}
