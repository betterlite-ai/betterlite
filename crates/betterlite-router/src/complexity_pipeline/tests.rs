#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::complexity_scoring as scoring;
use betterlite_models::decisions::Json;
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
    let pools = [
        ("SIMPLE", "fast"),
        ("MEDIUM", "base"),
        ("REASONING", "deep"),
    ]
    .map(|(name, model)| {
        (
            name.to_owned(),
            TierPool::Single(TierModelEntry {
                model_name: model.to_owned(),
                params: JsonMap::new(),
            }),
        )
    });
    TierSet {
        pools: BTreeMap::from(pools),
        labels: BTreeMap::new(),
        definitions: None,
        fallback: None,
        non_reasoning: false,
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
            context.metadata.get("principal"),
            Some(&Json::Text("owner".to_owned()))
        );
        Err(PluginCallError::Cancelled)
    }
}

const REQUEST: ClassifierRequest<'static> = ClassifierRequest {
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
    let plugin = PluginClassifier {
        plugin: None,
        tiers: &catalog,
        classifier_fallback: ClassifierFallback::DefaultModel,
        scorer: &scorer,
        timeout: Duration::from_secs(1),
        default_model: Some("deep"),
    };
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
    if custom {
        assert_eq!(answer.signals, ["classifier-failed:default-model"]);
    }
}

#[tokio::test]
async fn complexity_pipeline_boundaries() {
    let catalog = tiers();
    let scorer = Scorer::new(Config::resolve(&scoring::Config::default()).unwrap()).unwrap();
    let plugin = PluginClassifier {
        plugin: Some(&Cancel),
        tiers: &catalog,
        classifier_fallback: ClassifierFallback::DefaultModel,
        scorer: &scorer,
        timeout: Duration::from_secs(1),
        default_model: Some("deep"),
    };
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
        let answer = pool.resolve(
            ClassifierOutcome::DefaultModelFallback {
                signal: Some("classifier-circuit-open".to_owned()),
            },
            Some("judge"),
        );
        assert_eq!(answer.model, None);
        assert_eq!(answer.classification.tier.name(), "REASONING");
        assert_eq!(
            answer.classification.signals,
            ["classifier-failed:default-model", "classifier-circuit-open"]
        );
        let choice = Classification::llm(Tier::BuiltIn(ComplexityTier::Medium), None);
        let tagged = pool.resolve(ClassifierOutcome::Classified(choice.clone()), Some("judge"));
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
        assert_eq!(
            fields.get("predicted_tier"),
            Some(&Json::Text("SIMPLE".to_owned()))
        );
        let Some(Json::Object(probabilities)) = fields.get("probabilities") else {
            panic!("missing tier probabilities");
        };
        assert_eq!(probabilities.len(), 4);
        assert!(probabilities.contains_key("REASONING"));
    }
}
