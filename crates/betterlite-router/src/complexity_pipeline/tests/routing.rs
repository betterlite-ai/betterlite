use betterlite_config::sections::complexity_turn_overrides::KeywordTierRule;
use betterlite_prompts::message_content::Message;

use super::{Cause, Json, PipelineError, rstest};
use crate::complexity_pipeline::fixtures::{Mode, Scenario};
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

mod complexity_pipeline_boundaries {
    use super::{GateError, Json, Mode, PipelineError, messages, rstest, setup};
    use crate::llm_classifier::error::ClassifierError;

    #[tokio::test]
    async fn empty_skips_and_cancel_aborts() {
        let mut scene = setup();
        scene.mode = Mode::Cancelled;
        assert!(scene.decide(&[]).await.unwrap().is_none());
        let error = scene.decide(&messages("hello")).await.unwrap_err();
        assert!(matches!(
            error,
            PipelineError::Classifier(ClassifierError::Cancelled)
        ));
        assert!(scene.probes.lock().unwrap().is_empty());
    }

    #[rstest]
    #[case::at_top("REASONING", "force", "deep", None)]
    #[case::clamp("MEDIUM", "force", "base", None)]
    #[case::scored("MEDIUM", "title", "base", Some("plan_mode_floor"))]
    #[tokio::test]
    async fn plan_floor(
        #[case] floor: &str,
        #[case] ask: &str,
        #[case] model: &str,
        #[case] signal: Option<&str>,
    ) {
        let mut scene = setup();
        scene.mode = Mode::Cancelled;
        scene.settings.plan_mode_min_tier = Some(floor.to_owned());
        scene
            .settings
            .plan_mode_patterns
            .push("planning".to_owned());
        let mut body = messages("planning");
        body.first_mut().unwrap().role = "system".to_owned();
        body.extend(messages(ask));
        let answer = scene.decide(&body).await.unwrap().unwrap().response;
        assert_eq!(answer.model, model);
        let record = answer.routing_decision.unwrap();
        assert_eq!(record["cause"], Json::Text("plan_mode".to_owned()));
        assert_eq!(record["matched_keyword"], Json::Text("planning".to_owned()));
        if let Some(expected) = signal {
            assert_eq!(
                record["signals"],
                Json::List(vec![
                    Json::Text("housekeeping".to_owned()),
                    Json::Text(expected.to_owned())
                ])
            );
        } else {
            assert!(!record.contains_key("signals"));
        }
    }

    #[tokio::test]
    async fn image_rejection() {
        let scene = setup();
        let raw = r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.org/i"}}]}]"#;
        let body: Vec<_> = serde_json::from_str(raw).unwrap();
        let Err(PipelineError::Gate(error @ GateError::NoVisionCandidate { .. })) =
            scene.decide(&body).await
        else {
            panic!("expected a modality error");
        };
        assert_eq!(error.status_code(), 400);
        assert_eq!(error.error_type(), "BadRequestError");
    }
}
