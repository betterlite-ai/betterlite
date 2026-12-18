use std::collections::BTreeMap;
use std::future::pending;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_plugins::error::PluginCallError;
use betterlite_router::routing_plugins::{
    ClassifierPlugin, RoutingContext, RoutingPlugin, Verdict,
};
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use indexmap::IndexMap;
use serde_json::Number;

use super::{ClassifierSpec, KeepSpec};

pub(super) type Seen = Arc<Mutex<Vec<Vec<String>>>>;

// one deployment of the probe's model group per case model, told apart by litellm_params.model
pub(super) fn deployment(model: &str) -> DeploymentSpec {
    let params = JsonObject::from([("model".to_owned(), Json::Text(model.to_owned()))]);
    DeploymentSpec {
        model_name: "g".to_owned(),
        litellm_params: params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    }
}

pub(super) fn tier_set(tiers: &IndexMap<String, Vec<String>>) -> TierSet {
    let pools = tiers
        .iter()
        .map(|(tier, models)| {
            let entries = models
                .iter()
                .map(|model| TierModelEntry {
                    model_name: model.clone(),
                    params: IndexMap::new(),
                })
                .collect();
            (tier.clone(), TierPool::Pool(entries))
        })
        .collect();
    TierSet {
        definitions: None,
        pools,
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

// the case's scripted plugin: keep the listed models (all when none are listed) and count what is left
pub(super) struct Keep {
    pub(super) spec: KeepSpec,
    pub(super) seen: Seen,
}

#[async_trait]
impl RoutingPlugin for Keep {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        record(&self.seen, &context.candidate_models);
        let mut next = context.clone();
        if let Some(keep) = &self.spec.keep {
            next.candidate_models.retain(|model| keep.contains(model));
        }
        let left = Number::from(next.candidate_models.len());
        next.signals
            .insert(self.spec.signal.clone(), Json::Number(left));
        next.metadata
            .insert("pad".to_owned(), Json::Text("x".repeat(self.spec.pad)));
        if self.spec.echo {
            let raw = context.raw_messages.iter().cloned().map(Json::Object);
            next.signals
                .insert("raw".to_owned(), Json::List(raw.collect()));
            let structured = context
                .structured_messages
                .iter()
                .cloned()
                .map(Json::Object);
            next.signals
                .insert("structured".to_owned(), Json::List(structured.collect()));
        }
        serde_json::to_vec(&next).map_err(|_error| PluginCallError::Unavailable)
    }
}

pub(super) struct Classifier {
    pub(super) spec: ClassifierSpec,
    pub(super) seen: Seen,
}

#[async_trait]
impl ClassifierPlugin for Classifier {
    async fn classify(
        &self,
        context: &RoutingContext,
        _deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        record(&self.seen, &context.candidate_models);
        if self.spec.hang {
            return pending().await;
        }
        if self.spec.cancel {
            return Err(PluginCallError::Cancelled);
        }
        if self.spec.fail {
            return Err(PluginCallError::Raised {
                class: "builtins.RuntimeError".to_owned(),
            });
        }
        Ok(self
            .spec
            .label
            .clone()
            .map_or(Verdict::Declined, Verdict::Tier))
    }
}

fn record(seen: &Seen, models: &[String]) {
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(models.to_vec());
}
