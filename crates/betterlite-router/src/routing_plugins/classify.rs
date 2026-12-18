use std::time::Duration;

use betterlite_models::model_registration::JsonObject;
use tokio::time::timeout;
use tracing::warn;

use crate::complexity_placement::pools::{model_names, tier_pools};
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::{ComplexityTier, Tier, tier_severity_order};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
use crate::llm_classifier::service::{ClassifierRequest, FallbackSource, failure_outcome};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierPool, TierSet};

use super::error::PluginCallError;
use super::{ClassifierPlugin, PluginMessages, RoutingContext, Verdict};

pub const DEFAULT_MODEL_SIGNAL: &str = "classifier-failed:default-model";

// classifier_type custom: one router's plugin, its deadline and the fallback ladder it shares with the LLM classifier
pub struct PluginClassifier<'service> {
    pub plugin: Option<&'service dyn ClassifierPlugin>,
    pub tiers: &'service TierSet,
    pub classifier_fallback: ClassifierFallback,
    pub scorer: &'service Scorer,
    pub timeout: Duration,
    pub default_model: Option<&'service str>,
}

impl FallbackSource for PluginClassifier<'_> {
    fn fallback_settings(&self) -> (&TierSet, ClassifierFallback) {
        (self.tiers, self.classifier_fallback)
    }

    fn local_scorer(&self) -> &Scorer {
        self.scorer
    }
}

impl PluginClassifier<'_> {
    // ComplexityRouter._classify_with_plugin: a usable tier name wins, every other answer takes the fallback ladder
    pub async fn classify(
        &self,
        request: &ClassifierRequest<'_>,
        messages: PluginMessages,
        metadata: JsonObject,
    ) -> Result<Classification, ClassifierError> {
        let Some(plugin) = self.plugin else {
            return self.failed(request, "classifier_plugin is not set");
        };
        let context = RoutingContext {
            raw_messages: messages.raw_messages,
            structured_messages: messages.structured_messages,
            candidate_models: self.every_tier_model(),
            metadata,
            signals: JsonObject::new(),
        };
        let answer = timeout(self.timeout, plugin.classify(&context, self.timeout))
            .await
            .unwrap_or(Err(PluginCallError::TimedOut));
        let label = match answer {
            Err(PluginCallError::TimedOut) => {
                return self.failed(request, "classifier plugin timed out");
            }
            // CancelledError is not an Exception, so LiteLLM's broad handler lets it through
            Err(PluginCallError::Cancelled) => return Err(ClassifierError::Cancelled),
            Err(PluginCallError::Raised { .. } | PluginCallError::Unavailable) => {
                return self.failed(request, "classifier plugin failed");
            }
            Ok(Verdict::Declined) => {
                return self.failed(request, "classifier plugin declined to classify");
            }
            Ok(Verdict::NotText { .. }) => {
                return self.failed(request, "classifier plugin returned a non-string verdict");
            }
            Ok(Verdict::Tier(label)) => label,
        };
        let Some(tier) = self.tiers.resolve_classified_tier(&label) else {
            return self.failed(request, "classifier plugin returned an unknown tier");
        };
        if self
            .tiers
            .pools
            .get(tier.name())
            .is_none_or(TierPool::is_empty)
        {
            return self.failed(request, "classifier plugin returned a tier with no models");
        }
        let signal = format!("classifier-plugin:{}", tier.name());
        Ok(Classification {
            tier,
            score: None,
            signals: vec![signal],
            cause: RoutingDecisionCause::ClassifierPlugin,
            classifier_cost: None,
        })
    }

    // the candidates are a snapshot of every tier's models, so nothing a plugin does to them reaches the pool
    fn every_tier_model(&self) -> Vec<String> {
        let mut models = Vec::new();
        for name in self.tiers.tier_names() {
            if let Some(pool) = self.tiers.pools.get(name) {
                models.extend(model_names(pool));
            }
        }
        models
    }

    fn failed(
        &self,
        request: &ClassifierRequest<'_>,
        reason: &str,
    ) -> Result<Classification, ClassifierError> {
        warn!("ComplexityRouter: {reason}, falling back");
        match failure_outcome(self, request, None, None)? {
            ClassifierOutcome::Classified(classification) => Ok(classification),
            ClassifierOutcome::DefaultModelFallback { signal } => {
                Ok(default_model_outcome(self.tiers, self.default_model)
                    .with_signal(signal.as_deref()))
            }
        }
    }
}

// ComplexityRouter._default_model_fallback_outcome: the tier whose pool holds default_model, else MEDIUM
#[must_use]
pub fn default_model_outcome(tiers: &TierSet, default_model: Option<&str>) -> Classification {
    let pools = tier_pools(tiers);
    let holder = tier_severity_order(tiers.non_reasoning)
        .iter()
        .copied()
        .find(|candidate| {
            default_model.is_some_and(|model| {
                pools
                    .get(candidate.name())
                    .is_some_and(|pool| pool.iter().any(|name| name == model))
            })
        });
    Classification {
        tier: Tier::BuiltIn(holder.unwrap_or(ComplexityTier::Medium)),
        score: None,
        signals: vec![DEFAULT_MODEL_SIGNAL.to_owned()],
        cause: RoutingDecisionCause::DefaultModelFallback,
        classifier_cost: None,
    }
}
