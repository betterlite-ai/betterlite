use betterlite_config::sections::complexity_turn_overrides::KeywordTierRule;
use betterlite_prompts::message_content::Message;

use super::{Cause, Json, PipelineError, rstest};
use crate::complexity_pipeline::fixtures::scenario::{Mode, Scenario};
use crate::complexity_placement_gates::error::GateError;

pub(super) fn messages(text: &str) -> Vec<Message> {
    serde_json::from_str(&format!(r#"[{{"role":"user","content":"{text}"}}]"#)).unwrap()
}

pub(super) fn setup() -> Scenario {
    let mut scene = Scenario::default();
    scene.settings.housekeeping_cheapest = true;
    scene
        .settings
        .housekeeping_patterns
        .push("title".to_owned());
    scene.settings.keyword_tier_rules.push(KeywordTierRule {
        keywords: vec!["force".to_owned()],
        tier: "SIMPLE".to_owned(),
    });
    scene
}

#[rstest]
#[case::ordinary("hello", "fast", Cause::HeuristicScorer, None)]
#[case::literal("force", "fast", Cause::LiteralKeywordMatch, Some("force"))]
#[case::housekeeping("title", "fast", Cause::Housekeeping, Some("title"))]
#[case::keyword_first(
    "force title LITELLM ESCALATE",
    "base",
    Cause::LiteralKeywordMatch,
    Some("force")
)]
#[case::raised("title LITELLM ESCALATE", "base", Cause::Housekeeping, Some("title"))]
#[tokio::test]
async fn complexity_pipeline_behaviors(
    #[case] text: &str,
    #[case] model: &str,
    #[case] cause: Cause,
    #[case] matched: Option<&str>,
) {
    let scene = setup();
    let body = messages(text);
    let response = scene.decide(&body).await.unwrap().unwrap();
    assert_eq!(response.original_model, "probe");
    assert_eq!(response.response.model, model);
    assert_eq!(response.response.messages, Some(body));
    let record = response.response.routing_decision.unwrap();
    assert_eq!(
        record["cause"],
        serde_json::from_value::<Json>(serde_json::to_value(cause).unwrap()).unwrap()
    );
    assert_eq!(
        record.get("matched_keyword"),
        matched.map(|name| Json::Text(name.to_owned())).as_ref()
    );
    if text.contains("ESCALATE") {
        assert_eq!(record["escalated"], Json::Bool(true));
        assert_eq!(record.contains_key("signals"), cause == Cause::Housekeeping);
    }
}

mod complexity_pipeline_boundaries;
