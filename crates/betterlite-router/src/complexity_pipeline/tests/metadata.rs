use async_trait::async_trait;
use betterlite_config::sections::cache_cost_routing::Config;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::response_tool_calls::structured::StructuredMessageHandler;
use rand::{SeedableRng as _, rngs::StdRng};
use rust_decimal::Decimal;
use std::collections::BTreeMap;

use super::routing::{messages, setup};
use super::{Json, JsonMap};
use crate::cache_cost_routing::{
    CacheAwareChoice, CacheCostRouting, CachedModelChooser, ChooseCached, TierParams,
};
use crate::complexity_pipeline::fixtures::Mode;
use crate::complexity_scoring::tier::ComplexityTier;
use crate::routing_decision_headers::{
    RoutingValue, complexity_headers, replace_complexity_headers,
};

const CACHE: Config = Config {
    enabled: true,
    timeout_ms: 1000,
    output_tokens: 10,
};
static LABELS: BTreeMap<ComplexityTier, String> = BTreeMap::new();

struct Warm;
impl TierParams for Warm {
    fn params_for_model(&self, tier: &str, model: &str) -> JsonMap {
        assert_eq!((tier, model), ("MEDIUM", "base"));
        JsonMap::from([("reasoning_effort".to_owned(), Json::Text("high".to_owned()))])
    }
}
#[async_trait]
impl CachedModelChooser for Warm {
    async fn choose(&self, request: ChooseCached<'_>) -> Option<CacheAwareChoice> {
        assert_eq!(request.response.model, "fast");
        Some(CacheAwareChoice {
            model: "base".to_owned(),
            tier: "MEDIUM".to_owned(),
            deployment_id: "warm".to_owned(),
            original_cost: Decimal::ONE,
            estimated_cost: Decimal::ZERO,
        })
    }
}

#[tokio::test]
async fn complexity_pipeline_behaviors() {
    let mut scene = setup();
    scene.mode = Mode::Adaptive;
    scene.warm = Some(CacheCostRouting {
        config: &CACHE,
        tier_labels: &LABELS,
        params_for_model: &Warm,
        chooser: &Warm,
    });
    let mut kwargs = JsonMap::new();
    let mut random = StdRng::seed_from_u64(42);
    let response = scene
        .run(&messages("hello"), None, &mut kwargs, &mut random)
        .await
        .unwrap()
        .unwrap()
        .response;
    assert_eq!(response.model, "base");
    assert_eq!(*scene.probes.lock().unwrap(), ["base"]);
    let Json::Object(metadata) = &kwargs["metadata"] else {
        panic!("missing metadata");
    };
    assert_eq!(
        metadata["adaptive_router_chosen_model"],
        Json::Text("base".to_owned())
    );
    let Json::Object(nested) = &metadata["adaptive_router_decision"] else {
        panic!("missing decision");
    };
    assert_eq!(nested["chosen_model"], Json::Text("base".to_owned()));
    let record = response.routing_decision.unwrap();
    assert_eq!(record["cause"], Json::Text("prompt_cache_cost".to_owned()));
    check_headers(kwargs, record);
}

fn check_headers(mut kwargs: JsonMap, record: JsonMap) {
    let fields = JsonMap::from([("routing_decision".to_owned(), Json::Object(record))]);
    kwargs.insert("litellm_metadata".to_owned(), Json::Object(fields));
    let wire = serde_json::from_value(serde_json::to_value(kwargs).unwrap()).unwrap();
    let headers = complexity_headers(&wire);
    assert_eq!(headers["x-litellm-complexity-router-tier"], "MEDIUM");
    assert_eq!(
        headers["x-litellm-complexity-router-reasoning-effort"],
        "high"
    );
    assert_eq!(
        headers["x-litellm-complexity-router-cause"],
        "prompt_cache_cost"
    );
}

#[test]
fn complexity_pipeline_boundaries() {
    let raw = r#"{"metadata":{"routing_decision":{"router_type":"complexity","score":0.5,"tier":"  SIMPLE ","cause":"bad\nvalue","tier_litellm_params":[]}}}"#;
    let wire = serde_json::from_str(raw).unwrap();
    let headers = complexity_headers(&wire);
    assert_eq!(headers.len(), 2);
    assert_eq!(headers["x-litellm-complexity-router-tier"], "SIMPLE");
    assert_eq!(headers["x-litellm-complexity-router-score"], "0.5");
    let old = BTreeMap::from([
        (
            "x-litellm-complexity-router-cause".to_owned(),
            RoutingValue::Null,
        ),
        ("keep".to_owned(), RoutingValue::Bool(true)),
    ]);
    let replaced = replace_complexity_headers(&old, &headers);
    assert_eq!(replaced.len(), 3);
    assert_eq!(replaced["keep"], RoutingValue::Bool(true));
    assert!(!replaced.contains_key("x-litellm-complexity-router-cause"));
    assert!(complexity_headers(&RoutingValue::Null).is_empty());
}

struct Translated;
impl StructuredMessageHandler for Translated {
    fn get_structured_messages(&self, kwargs: &Object) -> Option<Vec<Message>> {
        Some(messages(kwargs.get("input")?.as_str()?))
    }
}
mod surface {
    use super::{Json, JsonMap, StdRng, Translated, setup};
    use rand::SeedableRng as _;
    #[tokio::test]
    async fn complexity_pipeline_behaviors() {
        let mut scene = setup();
        scene.handler = Some(&Translated);
        let mut kwargs = JsonMap::from([("input".to_owned(), Json::Text("hello".to_owned()))]);
        let result = scene
            .run(&[], None, &mut kwargs, &mut StdRng::seed_from_u64(2))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.response.model, "fast");
        assert_eq!(result.response.messages, None);
    }
}

mod compression {
    use super::{JsonMap, messages, setup};
    use betterlite_openai::chat::ChatMessage;
    use rand::{SeedableRng as _, rngs::StdRng};

    #[tokio::test]
    async fn complexity_pipeline_behaviors() {
        let scene = setup();
        let body = messages("force LITELLM ESCALATE");
        let resolved: Vec<ChatMessage> =
            serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
        let answer = scene
            .run(
                &body,
                Some(&resolved),
                &mut JsonMap::new(),
                &mut StdRng::seed_from_u64(2),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.response.model, "fast");
        assert_eq!(answer.response.messages, Some(body));
    }
}
