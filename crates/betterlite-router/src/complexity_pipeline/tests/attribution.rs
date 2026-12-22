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
