use super::{
    Cause, Classifier, ClassifierKind, Decimal, DefaultPool, HIGH, JsonMap, PluginMessages,
    REQUEST, capability_service, jev_service, remote, rstest, solver_service, tiers,
};

#[tokio::test]
async fn jev_forecast() {
    let service = jev_service();
    let catalog = tiers();
    let pool = DefaultPool {
        tiers: &catalog,
        model: None,
    };
    let answer = Classifier::Jev(&service, pool)
        .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
        .await
        .unwrap();
    assert_eq!(answer.model.as_deref(), Some("typesafe/jev-latest"));
    assert_eq!(answer.classification.tier, HIGH);
    assert!(
        answer
            .forecasts
            .jev_verdict
            .unwrap()
            .probabilities
            .contains_key("REASONING")
    );
}

#[tokio::test]
async fn capability_forecast() {
    let service = capability_service();
    let answer = Classifier::Capability(&service, "judge")
        .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
        .await
        .unwrap();
    assert_eq!(answer.model.as_deref(), Some("judge"));
    assert_eq!(answer.classification.classifier_cost, Some(Decimal::ONE));
    assert_eq!(answer.classification.cause, Cause::CapabilityClassifier);
    assert!(answer.forecasts.capability_forecast.is_some());
}

#[tokio::test]
async fn solver_timeout() {
    let service = solver_service();
    let answer = Classifier::LlmV2(&service, "judge")
        .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
        .await
        .unwrap();
    assert_eq!(answer.model.as_deref(), Some("judge"));
    assert_eq!(answer.classification.cause, Cause::LlmV2Fallback);
    assert_eq!(answer.classification.tier, HIGH);
    assert!(answer.forecasts.llm_v2_forecast.is_none());
}

#[rstest]
#[case::remote(ClassifierKind::Llm, Cause::LlmClassifier, Some("judge"))]
#[case::early(
    ClassifierKind::HeuristicFirst,
    Cause::HeuristicFirstShortCircuit,
    None
)]
#[case::hybrid(ClassifierKind::Hybrid, Cause::HybridShortCircuit, None)]
#[tokio::test]
async fn llm(#[case] kind: ClassifierKind, #[case] cause: Cause, #[case] name: Option<&str>) {
    let service = remote(kind);
    let catalog = tiers();
    let pool = DefaultPool {
        tiers: &catalog,
        model: None,
    };
    let answer = Classifier::Llm(&service, "judge", pool)
        .aclassify(&REQUEST, PluginMessages::default(), JsonMap::new())
        .await
        .unwrap();
    assert_eq!(answer.model.as_deref(), name);
    assert_eq!(answer.classification.cause, cause);
}
