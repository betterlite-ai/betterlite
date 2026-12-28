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
#[case::at_top("REASONING", "hello", "deep", None)]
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
