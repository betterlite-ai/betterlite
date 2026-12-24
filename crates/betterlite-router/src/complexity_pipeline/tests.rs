#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::complexity_scoring as scoring;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config::Config;
use crate::complexity_scoring::decision::RoutingDecisionCause as Cause;
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;
use crate::router_predicates::JsonMap;
use crate::routing_plugins::classify::PluginClassifier;
use crate::routing_plugins::error::PluginCallError;
use crate::routing_plugins::{ClassifierPlugin, PluginMessages, RoutingContext, Verdict};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::{TierModelEntry, TierPool, TierSet};

use super::{Classifier, PipelineError};

fn tiers() -> TierSet {
    let entry = TierModelEntry {
        model_name: "deep".to_owned(),
        params: IndexMap::new(),
    };
    TierSet {
        pools: IndexMap::from([("REASONING".to_owned(), TierPool::Single(entry))]),
        labels: BTreeMap::new(),
        definitions: None,
        fallback: None,
        non_reasoning: false,
    }
}

fn custom_classifier<'test>(
    catalog: &'test TierSet,
    scorer: &'test Scorer,
) -> PluginClassifier<'test> {
    PluginClassifier {
        plugin: None,
        tiers: catalog,
        classifier_fallback: ClassifierFallback::DefaultModel,
        scorer,
        timeout: Duration::from_secs(1),
        default_model: Some("deep"),
    }
}

struct Cancel;

#[async_trait]
impl ClassifierPlugin for Cancel {
    async fn classify(
        &self,
        context: &RoutingContext,
        _deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        assert_eq!(
            context.metadata["principal"],
            Json::Text("owner".to_owned())
        );
        Err(PluginCallError::Cancelled)
    }
}

const REQUEST: ClassifierRequest<'_> = ClassifierRequest {
    prompt: "hello",
    system_prompt: None,
    request_kwargs: None,
    messages: &[],
    markers: &[],
    encrypted_task: None,
};

#[rstest]
#[case::local(false, "SIMPLE", Cause::HeuristicScorer)]
#[case::missing_plugin(true, "REASONING", Cause::DefaultModelFallback)]
#[tokio::test]
async fn complexity_pipeline_behaviors(
    #[case] custom: bool,
    #[case] tier: &str,
    #[case] cause: Cause,
) {
    let catalog = tiers();
    let scorer = Scorer::new(Config::resolve(&scoring::Config::default()).unwrap()).unwrap();
    let plugin = custom_classifier(&catalog, &scorer);
    let classifier = if custom {
        Classifier::Custom(&plugin)
    } else {
        Classifier::Heuristic(&scorer)
    };
    let result = classifier
        .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
        .await
        .unwrap();
    let answer = result.classification;
    assert_eq!(answer.cause, cause);
    assert_eq!(answer.tier.name(), tier);
    assert_eq!(answer.score.is_none(), custom);
    assert_eq!(result.model, None);
}

#[tokio::test]
async fn complexity_pipeline_boundaries() {
    let scorer = Scorer::new(Config::resolve(&scoring::Config::default()).unwrap()).unwrap();
    let catalog = tiers();
    let mut plugin = custom_classifier(&catalog, &scorer);
    plugin.plugin = Some(&Cancel);
    let mut metadata = JsonMap::new();
    metadata.insert("principal".to_owned(), Json::Text("owner".to_owned()));
    let result = Classifier::Custom(&plugin)
        .aclassify(&REQUEST, PluginMessages::default(), metadata)
        .await;
    assert!(matches!(
        result,
        Err(PipelineError::Classifier(ClassifierError::Cancelled))
    ));
}

mod attribution;

mod adaptive;
mod classifiers;
mod metadata;
mod overrides;
mod placement;
mod routing;
