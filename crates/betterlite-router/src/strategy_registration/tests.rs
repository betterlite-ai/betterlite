#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_prompts::message_content::Message;

use crate::bandit_math::sampler::{QualitySampler, ScriptedSampler};
use crate::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use crate::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use crate::semantic_router::service::{CallerContext, RouteEmbedder};
use crate::strategy_registration::complexity::ComplexityDeclaration;
use crate::strategy_registration::declarations::{
    CatalogFacts, Declarations, Marker, MarkerDeployment, declarations,
};
use crate::strategy_registration::error::RegistrationError;
use crate::strategy_registration::registry::{Registries, Registry, StrategyKey};
use crate::strategy_registration::{Ports, StrategyRegistration};

mod strategy_registration_behaviors;
mod strategy_registration_boundaries;

pub(super) struct Embedder;

impl RouteEmbedder for Embedder {
    type Error = io::Error;

    fn embed_documents(
        &self,
        _model: &str,
        _texts: Vec<String>,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }

    fn embed_query(
        &self,
        _model: &str,
        _text: String,
        _raw_text: &str,
        _caller: &CallerContext,
    ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
        ready(Ok(Vec::new()))
    }
}

// registration never calls a classifier, so the completion only has to exist
struct Silent;

#[async_trait]
impl ClassifierCompletion for Silent {
    async fn complete(
        &self,
        _call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        Err(ClassifierCallError::Cancelled)
    }
}

#[async_trait]
impl CapabilityCompletion for Silent {
    async fn complete(
        &self,
        _call: &CapabilityCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        Err(ClassifierCallError::Cancelled)
    }
}

fn sampler() -> QualitySampler {
    QualitySampler::Scripted(Box::new(ScriptedSampler {
        samples: Vec::new(),
        position: 0,
    }))
}

pub(super) fn registration(completions: bool) -> StrategyRegistration<Embedder> {
    let classifier: Arc<dyn ClassifierCompletion> = Arc::new(Silent);
    let capability: Arc<dyn CapabilityCompletion> = Arc::new(Silent);
    StrategyRegistration {
        ports: Ports {
            embedder: Arc::new(Embedder),
            classifier: completions.then_some(classifier),
            capability: completions.then_some(capability),
            clock: Arc::new(|| 0.0_f64),
            sampler,
        },
        published: ArcSwap::from_pointee(Registries::default()),
        writes: Mutex::new(()),
    }
}

pub(super) fn load(yaml: &str) -> Declarations {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    declarations(&config).unwrap()
}

// one complexity router deployment whose complexity_router_config is the given YAML block
pub(super) fn complexity(config: &str) -> (MarkerDeployment, CatalogFacts) {
    let yaml = format!(
        "model_list:\n  - model_name: tiered\n    litellm_params:\n      model: auto_router/complexity_router\n      complexity_router_config:\n{config}"
    );
    let Declarations { mut markers, facts } = load(&yaml);
    (markers.remove(0), facts)
}

pub(super) fn declared(deployment: &mut MarkerDeployment) -> &mut ComplexityDeclaration {
    let Marker::Complexity(declared) = &mut deployment.marker else {
        panic!("the deployment is not a complexity router");
    };
    declared
}

pub(super) fn register(
    registration: &StrategyRegistration<Embedder>,
    deployment: &MarkerDeployment,
    facts: &CatalogFacts,
) -> Result<(), RegistrationError> {
    registration.upsert(None, deployment, facts).map(drop)
}

pub(super) fn slots<S>(registry: &Registry<S>) -> Vec<StrategyKey> {
    let mut keys = Vec::new();
    for (model_name, tagged) in &registry.entries {
        for entry in tagged {
            keys.push(StrategyKey {
                model_name: model_name.clone(),
                tags: entry.tags.clone(),
            });
        }
    }
    keys
}

pub(super) fn key(model_name: &str, tags: &[&str]) -> StrategyKey {
    StrategyKey {
        model_name: model_name.to_owned(),
        tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
    }
}

// the model a quality router answers for a request with no user turn: its default model
pub(super) fn quality_default(
    registration: &StrategyRegistration<Embedder>,
    model_name: &str,
) -> String {
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role": "system", "content": "be brief"}]"#).unwrap();
    let published = registration.published.load_full();
    let tagged = published.quality.entries.get(model_name).unwrap();
    let router = &tagged.first().unwrap().strategy;
    let mut metadata = None;
    router
        .pre_route(Some(&messages), &mut metadata)
        .unwrap()
        .unwrap()
        .model
}
