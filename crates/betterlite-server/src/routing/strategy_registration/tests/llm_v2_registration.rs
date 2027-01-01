use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::strategy_registration::complexity::classifier::Classifier;
use rstest::rstest;

use super::classifier_registration::{classified_router, installed, registered};
use crate::app::inference::evals::tests::capture;
use crate::routing::strategy_registration::start;
use crate::server::ServerError;

const LLM_V2: &str = "        llm_v2_config: {efficient_tier: SIMPLE, capable_tier: MEDIUM, efficient_profile: fast, capable_profile: capable, harness: harness, max_quality_gap: 0.1}\n";
const INSIDE_THE_GAP: &str = r#"{"crux":"the crux","demands":{"reasoning":"multistep","scope":"coupled","specification":"ambiguous"},"verification":"partial","forecasts":{"efficient":{"likely_failure":"efficient fails","p_solve":0.9},"capable":{"likely_failure":"capable fails","p_solve":0.95}}}"#;
const OUTSIDE_THE_GAP: &str = r#"{"crux":"the crux","demands":{"reasoning":"multistep","scope":"coupled","specification":"ambiguous"},"verification":"partial","forecasts":{"efficient":{"likely_failure":"efficient fails","p_solve":0.5},"capable":{"likely_failure":"capable fails","p_solve":0.95}}}"#;

#[rstest]
#[case::inside_the_gap(INSIDE_THE_GAP, "SIMPLE", RoutingDecisionCause::LlmV2Classifier)]
#[case::outside_the_gap(OUTSIDE_THE_GAP, "MEDIUM", RoutingDecisionCause::LlmV2Classifier)]
#[case::malformed("not a forecast", "MEDIUM", RoutingDecisionCause::LlmV2Fallback)]
#[tokio::test]
async fn llm_v2_classifies_through_the_gateway_router(
    #[case] content: &str,
    #[case] tier: &str,
    #[case] cause: RoutingDecisionCause,
) {
    let (state, provider) = registered("llm_v2", LLM_V2, content).await;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let strategy = &published.complexity.entries["judged"][0].strategy;
    let Classifier::LlmV2(solver) = &strategy.classifier else {
        panic!("expected the llm_v2 classifier");
    };
    assert_eq!(solver.model, "judge");
    let request = ClassifierRequest {
        prompt: "Refactor the parser so the lexer and the grammar share one token table.",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    let outcome = solver.service.classify(&request).await.unwrap();
    let sent = capture(provider).await.unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer judge-key"),
        "{}",
        sent.head
    );
    assert!(sent.body.contains(r#""max_tokens":1024"#), "{}", sent.body);
    assert!(
        sent.body.contains(r#""type":"json_schema""#),
        "{}",
        sent.body
    );
    assert_eq!(outcome.tier.name(), tier);
    assert_eq!(outcome.cause, cause);
}

// ComplexityRouterConfig.model_validate raises in __init__, after LLMV2Config checked its own profiles
#[rstest]
#[case::fallback_override(
    "        classifier_fallback: default_model\n",
    LLM_V2,
    "llm_v2 always fails closed to capable_tier; classifier_fallback cannot override it"
)]
#[case::profile_missing(
    "",
    "        llm_v2_config: {efficient_tier: SIMPLE, capable_tier: MEDIUM, max_quality_gap: 0.1}\n",
    "efficient_profile requires text or a known efficient_profile_preset"
)]
#[tokio::test]
async fn llm_v2_config_checks_fail_the_registration(
    #[case] options: &str,
    #[case] solver: &str,
    #[case] message: &str,
) {
    let router = classified_router(
        "llm_v2",
        "classifier_llm_config: {model: judge, timeout_ms: 10000}",
    );
    let (state, _provider) = installed("{}", &|_address| format!("{router}{options}{solver}"));
    let ServerError::StrategyRegistration(source) = start(&state).await.unwrap_err() else {
        panic!("expected the registration error");
    };
    assert_eq!(source.to_string(), message);
}
