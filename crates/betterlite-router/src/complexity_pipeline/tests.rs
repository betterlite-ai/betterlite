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
        pools: BTreeMap::from([("REASONING".to_owned(), TierPool::Single(entry))]),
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

mod attribution {
    use crate::complexity_pipeline::DefaultPool;
    use crate::complexity_scoring::tier::{ComplexityTier, Tier};
    use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
    use crate::tier_artifact_predictor::artifact::resolve_tier_artifact;
    use crate::tier_artifact_predictor::predictor::{TierArtifactPredictor, TierSuccessPredictor};
    use betterlite_config::sections::tier_artifact_predictor::ArtifactSource;

    use super::{Classifier, Json, JsonMap, PluginMessages, REQUEST, tiers};

    #[test]
    fn complexity_pipeline_behaviors() {
        let catalog = tiers();
        let pool = DefaultPool {
            tiers: &catalog,
            model: Some("deep"),
        };
        let mut answer = pool.resolve(
            ClassifierOutcome::DefaultModelFallback {
                signal: Some("classifier-circuit-open".to_owned()),
            },
            Some("judge"),
        );
        assert_eq!(answer.model, None);
        let pool_tier = answer.classification.tier.clone();
        assert!(answer.report_tier(&pool_tier, None, true).is_none());
        assert_eq!(
            answer.classification.signals,
            [
                "classifier-failed:default-model",
                "classifier-circuit-open",
                "plugin-filtered-pool:REASONING"
            ]
        );
        let failed = ClassifierOutcome::DefaultModelFallback { signal: None };
        let mut floored = pool.resolve(failed, None);
        let tier = floored.report_tier(&pool_tier, Some("plan"), false);
        assert_eq!(tier, Some(&pool_tier));
        assert_eq!(floored.classification.signals.len(), 1);
        let choice = Classification::llm(Tier::BuiltIn(ComplexityTier::Medium), None);
        let mut tagged = pool.resolve(ClassifierOutcome::Classified(choice.clone()), Some("judge"));
        assert!(tagged.report_tier(&choice.tier, None, true).is_some());
        assert_eq!(tagged.classification, choice);
        assert_eq!(tagged.model.as_deref(), Some("judge"));
    }

    #[tokio::test]
    async fn complexity_pipeline_boundaries() {
        let artifact =
            resolve_tier_artifact(&ArtifactSource::BuiltIn("ultrafeedback".to_owned())).unwrap();
        let predictor =
            TierArtifactPredictor::new(TierSuccessPredictor::new(artifact, Some(0.0_f64)).unwrap())
                .unwrap();
        let answer = Classifier::HeuristicV2(&predictor)
            .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
            .await
            .unwrap();
        assert_eq!(answer.classification.tier.name(), "SIMPLE");
        let Some(Json::Object(fields)) = answer.forecasts.heuristic_v2_forecast else {
            panic!("missing forecast");
        };
        assert_eq!(fields["predicted_tier"], Json::Text("SIMPLE".to_owned()));
        assert!(matches!(&fields["probabilities"], Json::Object(values) if values.len() == 4));
    }
}

mod adaptive {
    use super::{Cause, rstest};
    use crate::complexity_pipeline::adaptive::AdaptiveRequest;
    use crate::complexity_scoring::tier::{ComplexityTier, Tier};

    #[rstest]
    #[case::capability(Cause::CapabilityClassifier, None, Some(&HIGH), None)]
    #[case::fallback(Cause::CapabilityClassifierFallback, None, Some(&HIGH), None)]
    #[case::context(Cause::LlmClassifier, Some(&LOW), Some(&HIGH), None)]
    #[case::ceiling(Cause::Housekeeping, None, Some(&LOW), Some(&HIGH))]
    fn complexity_pipeline_boundaries(
        #[case] cause: Cause,
        #[case] original_tier: Option<&Tier>,
        #[case] floor: Option<&Tier>,
        #[case] ceiling: Option<&Tier>,
    ) {
        let query = AdaptiveRequest {
            tier: &HIGH,
            prompt: "ask",
            cause,
            plan_floor: Some(&LOW),
            original_tier,
            context: None,
        };
        let pick = query.bounds();
        assert_eq!(pick.hard_floor, floor);
        assert_eq!(pick.hard_ceiling, ceiling);
    }
    const LOW: Tier = Tier::BuiltIn(ComplexityTier::Simple);
    const HIGH: Tier = Tier::BuiltIn(ComplexityTier::Reasoning);
}
mod classifiers;
mod metadata;
mod overrides;
mod placement;
mod routing;
