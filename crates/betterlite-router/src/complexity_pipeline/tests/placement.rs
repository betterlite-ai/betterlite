use super::routing::{messages, setup};
use super::{Json, JsonMap, rstest};
use crate::classifier_context::images::VisionSettings;
use crate::complexity_pipeline::PipelineError;
use crate::complexity_pipeline::fixtures::Mode;
use crate::complexity_pipeline::session::Draw;
use crate::complexity_placement_gates::error::GateError;
use crate::tier_definitions::checks::ClassifierKind;
use betterlite_prompts::message_content::Message;
use rand::{Rng, SeedableRng as _, rngs::StdRng};
use std::sync::Mutex;

fn picture() -> Vec<Message> {
    let raw = r#"[{"role":"user","content":[{"type":"text","text":"hello"},{"type":"image_url","image_url":{"url":"https://example.org/i"}}]}]"#;
    serde_json::from_str(raw).unwrap()
}

fn session() -> JsonMap {
    let key = Json::Text("turn".to_owned());
    let fields = JsonMap::from([("session_id".to_owned(), key)]);
    JsonMap::from([("metadata".to_owned(), Json::Object(fields))])
}

#[test]
fn complexity_pipeline_boundaries() {
    let mut source = StdRng::seed_from_u64(419);
    let mut expected = source.clone();
    let shared: Mutex<&mut (dyn Rng + Send)> = Mutex::new(&mut source);
    let mut draw = Draw(&shared);
    assert_eq!(draw.next_u32(), expected.next_u32());
    assert_eq!(draw.next_u64(), expected.next_u64());
    let mut actual = [0_u8; 9];
    let mut bytes = [0_u8; 9];
    expected.fill_bytes(&mut bytes);
    draw.fill_bytes(&mut actual);
    assert_eq!(actual, bytes);
}

mod complexity_pipeline_behaviors {
    use super::{
        ClassifierKind, GateError, Json, Mode, PipelineError, StdRng, VisionSettings, messages,
        picture, rstest, session, setup,
    };
    use betterlite_prompts::message_content::Message;
    use rand::SeedableRng as _;

    use crate::compaction_history::contracts::Surface;
    use crate::compaction_state::initialize_compaction_state;
    use crate::complexity_pipeline::fixtures::Scenario;
    use betterlite_config::sections::router_compaction::ContextCompactionConfig;
    use std::sync::Arc;
    fn assert_context(scene: &Scenario) {
        let captured = scene.classification.lock().unwrap();
        let context = captured.as_ref().unwrap();
        assert_eq!(
            context.raw_messages.first().unwrap()["content"],
            Json::Text("hello".to_owned())
        );
        assert_eq!(
            context.structured_messages.first().unwrap()["role"],
            Json::Text("user".to_owned())
        );
        assert_eq!(
            context.metadata["session_id"],
            Json::Text("turn".to_owned())
        );
        assert_eq!(
            context.candidate_models,
            ["fast", "blocked", "base", "sight", "deep"]
        );
    }

    #[rstest]
    #[case::direct(Mode::Defaulted, "blocked", None)]
    #[case::policy(Mode::Filtered, "base", None)]
    #[case::ordinary(Mode::Heuristic, "fast", Some("SIMPLE"))]
    #[tokio::test]
    async fn policy(#[case] mode: Mode, #[case] model: &str, #[case] tier: Option<&str>) {
        let mut scene = setup();
        scene.mode = mode;
        scene.default_model = Some("blocked".to_owned());
        let mut kwargs = session();
        let body = messages("hello");
        let answer = scene
            .run(&body, None, &mut kwargs, &mut StdRng::seed_from_u64(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.response.model, model);
        let decision = answer.response.routing_decision.unwrap();
        assert_eq!(
            decision.get("tier"),
            tier.map(|name| Json::Text(name.to_owned())).as_ref()
        );
        if mode == Mode::Filtered {
            assert_context(&scene);
            assert_eq!(
                decision["signals"],
                Json::List(vec![
                    Json::Text("classifier-failed:default-model".to_owned()),
                    Json::Text("plugin-filtered-pool:MEDIUM".to_owned())
                ])
            );
        }
    }

    #[tokio::test]
    async fn no_ask() {
        let mut scene = setup();
        let body = messages("<system-reminder>force</system-reminder>");
        let result = scene.decide(&body).await.unwrap().unwrap().response;
        assert_eq!(result.model, "base");
        assert_eq!(
            result.routing_decision.unwrap()["cause"],
            Json::Text("default_fallback".to_owned())
        );
        scene.default_model = Some("outside".to_owned());
        let direct = scene.decide(&body).await.unwrap().unwrap().response;
        assert_eq!(direct.model, "outside");
        assert!(!direct.routing_decision.unwrap().contains_key("tier"));
        scene.mode = Mode::Filtered;
        assert_eq!(
            scene.decide(&body).await.unwrap().unwrap().response.model,
            "base"
        );
    }

    #[tokio::test]
    async fn image_only() {
        let mut scene = setup();
        scene.settings.classifier_type = ClassifierKind::Llm;
        scene.classifier_vision = Some(VisionSettings {
            enabled: true,
            max_images: 1,
            model_declares_vision_support: true,
        });
        scene.vision = vec!["base".to_owned(), "fast".to_owned()];
        let raw = r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,abc"}}]}]"#;
        let body: Vec<Message> = serde_json::from_str(raw).unwrap();
        let record = scene
            .decide(&body)
            .await
            .unwrap()
            .unwrap()
            .response
            .routing_decision
            .unwrap();
        assert_eq!(record["cause"], Json::Text("heuristic_scorer".to_owned()));
    }

    #[tokio::test]
    async fn adaptive_replay() {
        let mut scene = setup();
        scene.mode = Mode::Adaptive;
        scene.session.session_affinity = true;
        let mut kwargs = session();
        let mut random = StdRng::seed_from_u64(42);
        let first = scene
            .run(&messages("hello"), None, &mut kwargs, &mut random)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.response.model, "fast");
        let Json::Object(metadata) = &kwargs["metadata"] else {
            panic!("missing adaptive metadata");
        };
        assert_eq!(
            metadata["adaptive_router_chosen_model"],
            Json::Text("fast".to_owned())
        );
        assert!(metadata.contains_key("adaptive_router_decision"));
        assert!(scene.pin.lock().unwrap().is_some());
        scene.vision.push("base".to_owned());
        let second = scene
            .run(&picture(), None, &mut kwargs, &mut random)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.response.model, "base");
        let record = second.response.routing_decision.unwrap();
        assert_eq!(
            record["cause"],
            Json::Text("modality_pin_override".to_owned())
        );
        let Json::Object(updated) = &kwargs["metadata"] else {
            panic!("missing adaptive metadata");
        };
        assert_eq!(
            updated["adaptive_router_chosen_model"],
            Json::Text("base".to_owned())
        );
    }

    #[tokio::test]
    async fn replay_error() {
        let mut scene = setup();
        scene.session.session_affinity = true;
        let mut kwargs = session();
        let mut random = StdRng::seed_from_u64(42);
        let initial = scene
            .run(&messages("hello"), None, &mut kwargs, &mut random)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(initial.response.model, "fast");
        assert!(scene.pin.lock().unwrap().is_some());
        let err = scene
            .run(&picture(), None, &mut kwargs, &mut random)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PipelineError::Gate(GateError::NoVisionCandidate { .. })
        ));
    }

    #[tokio::test]
    async fn short_window() {
        let mut scene = setup();
        scene.windows.insert("fast".to_owned(), 2);
        scene.windows.insert("base".to_owned(), 128);
        let state = initialize_compaction_state::<()>(None, Surface::Responses);
        scene.compaction = Some(Arc::clone(&state));
        let small = scene
            .decide(&messages("hello"))
            .await
            .unwrap()
            .unwrap()
            .response;
        assert_eq!(small.model, "base");
        let record = small.routing_decision.unwrap();
        assert_eq!(record["context_escalated"], Json::Bool(true));
        assert_eq!(
            record["context_escalation_original_tier"],
            Json::Text("SIMPLE".to_owned())
        );
        state.lock().unwrap().config = Some(ContextCompactionConfig::default());

        let pending = scene
            .decide(&messages("hello"))
            .await
            .unwrap()
            .unwrap()
            .response;
        assert_eq!(pending.model, "fast");
    }

    #[tokio::test]
    async fn recovery() {
        let mut scene = setup();
        scene.vision = vec!["sight".to_owned(), "deep".to_owned()];
        scene.unhealthy = Some("sight".to_owned());
        let result = scene.decide(&picture()).await.unwrap().unwrap();
        assert_eq!(result.response.model, "deep");
        assert_eq!(
            result.response.routing_decision.unwrap()["cause"],
            Json::Text("health_failover".to_owned())
        );
        assert_eq!(*scene.probes.lock().unwrap(), ["sight", "deep"]);
    }

    #[tokio::test]
    async fn fresh_rejection_no_pin() {
        let mut scene = setup();
        scene.session.session_affinity = true;
        let error = scene
            .run(
                &picture(),
                None,
                &mut session(),
                &mut StdRng::seed_from_u64(1),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            PipelineError::Gate(GateError::NoVisionCandidate { .. })
        ));
        assert!(scene.pin.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn on_floor_failure() {
        let mut scene = setup();
        scene.default_model = Some("outside".to_owned());
        scene.mode = Mode::Defaulted;
        scene.settings.plan_mode_min_tier = Some("MEDIUM".to_owned());
        scene.settings.plan_mode_patterns.push("active".to_owned());
        let mut body = messages("active");
        body.first_mut().unwrap().role = "system".to_owned();
        body.extend(messages("hello"));
        let answer = scene.decide(&body).await.unwrap().unwrap();
        assert_eq!(answer.response.model, "base");
        let record = answer.response.routing_decision.unwrap();
        assert_eq!(record["tier"], Json::Text("MEDIUM".to_owned()));
        assert_eq!(
            record["cause"],
            Json::Text("default_model_fallback".to_owned())
        );
        let failed = scene
            .decide(&messages("LITELLM ESCALATE"))
            .await
            .unwrap()
            .unwrap()
            .response;
        assert_eq!(failed.model, "outside");
        let fallback = failed.routing_decision.unwrap();
        assert_eq!(fallback["escalated"], Json::Bool(false));
        assert_eq!(
            fallback["signals"],
            Json::List(vec![Json::Text(
                "classifier-failed:default-model".to_owned()
            )])
        );
    }
}
