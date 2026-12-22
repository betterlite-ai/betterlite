mod complexity_pipeline_behaviors {
    use super::super::Json;
    use super::super::routing::{messages, setup};
    use crate::complexity_pipeline::fixtures::Mode;
    use crate::complexity_pipeline::tests::tiers;
    use crate::complexity_turn_overrides::semantic::SemanticKeywordIndex;
    use crate::semantic_router::service::{CallerContext, RouteEmbedder};
    use betterlite_config::sections::complexity_turn_overrides::KeywordMatching;
    use betterlite_prompts::message_content::Message;
    use std::convert::Infallible;
    use std::future::{Future, ready};
    use std::sync::Arc;

    struct Encoder;
    impl RouteEmbedder for Encoder {
        type Error = Infallible;
        fn embed_documents(
            &self,
            _model: &str,
            texts: Vec<String>,
        ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
            ready(Ok(vec![vec![1.0_f64, 0.0_f64]; texts.len()]))
        }
        fn embed_query(
            &self,
            _model: &str,
            text: String,
            _raw_text: &str,
            _caller: &CallerContext,
        ) -> impl Future<Output = Result<Vec<Vec<f64>>, Self::Error>> + Send {
            assert_eq!(text, "hello");
            ready(Ok(vec![vec![1.0_f64, 0.0_f64]]))
        }
    }

    #[tokio::test]
    async fn semantic_hit() {
        let mut scene = setup();
        scene.mode = Mode::Cancelled;
        scene.settings.embedding_model = Some("encoder".to_owned());
        scene.settings.keyword_matching = KeywordMatching::Semantic;
        "REASONING".clone_into(&mut scene.settings.keyword_tier_rules.first_mut().unwrap().tier);
        let index =
            SemanticKeywordIndex::new(&scene.settings, &tiers(), Arc::new(Encoder)).unwrap();
        scene.semantic = Some(Arc::new(index));
        let answer = scene.decide(&messages("hello")).await.unwrap().unwrap();
        assert_eq!(answer.response.model, "deep");
        let record = answer.response.routing_decision.unwrap();
        assert_eq!(
            record["cause"],
            Json::Text("semantic_keyword_match".to_owned())
        );
        assert!(!record.contains_key("matched_keyword"));
    }

    #[tokio::test]
    async fn stall_after_keyword() {
        let mut scene = setup();
        scene.settings.stall_escalation_enabled = true;
        scene.settings.stall_escalation_window = 2;
        scene.settings.stall_repeat_threshold = 2;
        let mut body = messages("force LITELLM ESCALATE");
        let raw = r#"{"role":"assistant","tool_calls":[{"id":"one","type":"function","function":{"name":"repeat","arguments":"{}"}}]}"#;
        let tool: Message = serde_json::from_str(raw).unwrap();
        body.push(tool.clone());
        assert_eq!(
            scene.decide(&body).await.unwrap().unwrap().response.model,
            "base"
        );
        body.push(tool);
        let response = scene.decide(&body).await.unwrap().unwrap().response;
        assert_eq!(response.model, "sight");
        let record = response.routing_decision.unwrap();
        assert_eq!(record["conversation_continuing"], Json::Bool(true));
        assert_eq!(
            record["signals"],
            Json::List(vec![Json::Text("stall_escalation".to_owned())])
        );
    }
}
