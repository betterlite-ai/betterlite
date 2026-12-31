use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router_ports::completion_ports::routing::eligibility::DeploymentHealth;
use betterlite_sdk::router_completion::types::RouterError;
use chrono::{DateTime, Utc};
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, timeout};

use crate::proxy_router::tests::router_over;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::automatic_router_pipeline::ServerHook;
use crate::routing::strategy_registration::{start, start_with_classifier};
use crate::state::ServerState;

const MODELS: &str = r#"[
    {"model_name":"smart","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"}}}},
    {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
    {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"variable"}},
    {"model_name":"big","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"fixed"}}
]"#;

struct Health(bool);

#[async_trait]
impl GroupEligibility for Health {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        assert!(probe.health_check_probe);
        if self.0 {
            pending::<()>().await;
        }
        Ok(true)
    }
}

#[async_trait]
impl DeploymentHealth for Health {
    async fn healthy_for(
        &self,
        _router: &ProxyRouter,
        _auth: &UserAPIKeyAuth,
        _probe: EligibilityProbe<'_>,
    ) -> Result<Vec<DeploymentSpec>, RouterError> {
        panic!("no cache comparison was requested")
    }
}

async fn route(
    state: &Arc<ServerState>,
    surface: Surface,
    messages: Option<&[Message]>,
    input: Option<&Json>,
    health: &Health,
) -> Option<PreRoutingResponse> {
    let router = state.shared.router.get().unwrap();
    let service = ServerHook {
        state,
        router: &router,
        caller: None,
        eligibility: health,
        surface,
        compaction: None,
        model_hop_armed: false,
        deadline: Instant::now() + Duration::from_secs(2),
    };
    let mut kwargs = JsonMap::new();
    let request = Request::default();
    let call = HookCall {
        model: "smart",
        request_kwargs: &mut kwargs,
        messages,
        input,
        specific_deployment: false,
        request: &request,
    };
    let mut rng = StdRng::seed_from_u64(42);
    service.hook(call, None, &mut rng).await.unwrap()
}

#[rstest]
#[case::chat(Surface::Chat)]
#[case::responses(Surface::Responses)]
#[tokio::test]
async fn absent_conversation_skips_semantic_index(#[case] surface: Surface) {
    let state = state_for(&empty_config());
    let entries = serde_json::from_str(
        r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/semantic",
            "auto_router_config":"{\"routes\":[{\"name\":\"fast\",\"utterances\":[\"hello\"]}]}",
            "auto_router_default_model":"fast","auto_router_embedding_model":"embed"}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}}
    ]"#,
    )
    .unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    assert!(
        live.registration
            .published
            .load()
            .semantic
            .entries
            .contains_key("smart")
    );
    assert_eq!(
        route(&state, surface, None, None, &Health(false)).await,
        None
    );
}

#[tokio::test(start_paused = true)]
async fn stalled_probe_uses_remaining_deadline() {
    let state = state_for(&empty_config());
    let entries = serde_json::from_str(MODELS).unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    start(&state).await.unwrap();
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let start_time = Instant::now();
    let pick = route(&state, Surface::Chat, Some(&messages), None, &Health(true));
    let answer = timeout(Duration::from_secs(3), pick)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.model, "fast");
    assert_eq!(start_time.elapsed(), Duration::from_secs(2));
}

struct Billing(DateTime<Utc>);

impl ReceivedClock for Billing {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

#[rstest]
#[case::peak("2025-01-03T08:59:59Z", "variable")]
#[case::off_peak("2025-01-03T09:00:00Z", "fixed")]
#[tokio::test]
async fn baseline_uses_billing_time(#[case] when: &str, #[case] expected: &str) {
    let mut state = state_for(&empty_config());
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.clock =
        Arc::new(Billing(when.parse().unwrap()));
    let entries = serde_json::from_str(MODELS).unwrap();
    let router = router_over(&state.config, entries);
    let prices: JsonMap = serde_json::from_str(r#"{
        "fixed":{"input_cost_per_token":2,"output_cost_per_token":2,"cache_read_input_token_cost":2},
        "variable":{"input_cost_per_token":3,"output_cost_per_token":3,"cache_read_input_token_cost":3,
            "off_peak_pricing":{"hours_utc":"09:00-10:00","input_cost_per_token":1,"output_cost_per_token":1,"cache_read_input_token_cost":1}}
    }"#).unwrap();
    router.registry.lock().unwrap().model_cost.extend(prices);
    assert!(state.shared.router.install(router));
    start(&state).await.unwrap();
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let answer = route(&state, Surface::Chat, Some(&messages), None, &Health(false))
        .await
        .unwrap();
    assert_eq!(
        answer.routing_decision.unwrap()["savings_baseline_deployment_id"],
        Json::Text(expected.to_owned())
    );
}

#[derive(Default)]
struct Judge(Mutex<Vec<Option<Json>>>);

#[async_trait]
impl ClassifierCompletion for Judge {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        let task = call.native.as_ref().map(|payload| {
            assert!(payload.require_encrypted_task_support);
            assert!(!payload.store);
            payload.input.last().unwrap().clone()
        });
        self.0.lock().unwrap().push(task);
        Ok(ClassifierReply {
            content: r#"{"tier":"SIMPLE"}"#.to_owned(),
            cost: None,
        })
    }
}

#[rstest]
#[case::current(true)]
#[case::earlier(false)]
#[tokio::test]
async fn only_current_encrypted_task_goes_native(#[case] current: bool) {
    let state = state_for(&empty_config());
    let entries = serde_json::from_str(r#"[
        {"model_name":"smart","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"},"classifier_type":"llm","classifier_llm_config":{"model":"judge","timeout_ms":10000}}}},
        {"model_name":"judge","litellm_params":{"model":"openai/gpt-4o"}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
        {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"}}
    ]"#).unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    let judge = Arc::new(Judge::default());
    start_with_classifier(&state, Arc::<Judge>::clone(&judge), None)
        .await
        .unwrap();
    let encrypted: Json = serde_json::from_str(
        r#"{"type":"agent_message","content":[
        {"type":"input_text","text":"Investigate this issue."},
        {"type":"encrypted_content","encrypted_content":"opaque"}
    ]}"#,
    )
    .unwrap();
    let mut items = vec![encrypted.clone()];
    if !current {
        items.push(
            serde_json::from_str(r#"{"role":"user","content":"Explain the answer."}"#).unwrap(),
        );
    }
    let input = Json::List(items);
    let reply = route(
        &state,
        Surface::Responses,
        None,
        Some(&input),
        &Health(false),
    );
    let answer = reply.await.unwrap();
    assert_eq!(answer.model, "fast");
    assert_eq!(*judge.0.lock().unwrap(), [current.then_some(encrypted)]);
}

#[tokio::test]
async fn keyword_indexes_follow_tagged_instances() {
    use crate::routing::automatic_router_pipeline::resources::slot;
    use crate::routing::strategy_registration::catalog::{Admission, release};

    let state = state_for(&empty_config());
    let entries = serde_json::from_str(r#"[
        {"model_name":"smart","model_info":{"id":"a"},"litellm_params":{"model":"auto_router/complexity_router","tags":["red"],
            "complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"},"semantic_keyword_matching":true,
                "embedding_model":"openai/text-embedding-3-small","keyword_tier_rules":[{"keywords":["bill"],"tier":"SIMPLE"}]}}},
        {"model_name":"smart","model_info":{"id":"b"},"litellm_params":{"model":"auto_router/complexity_router","tags":["blue"],
            "complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"},"semantic_keyword_matching":true,
                "embedding_model":"openai/text-embedding-3-small","keyword_tier_rules":[{"keywords":["code"],"tier":"MEDIUM"}]}}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
        {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"}}
    ]"#).unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );
    start(&state).await.unwrap();
    let live = state.shared.strategies.get().unwrap();
    let snapshot = live.registration.published.load_full();
    let tagged = &snapshot.complexity.entries["smart"];
    let left = Arc::clone(live);
    let red = Arc::clone(&tagged[0].strategy);
    let pending_slot = spawn_blocking(move || slot(&left, &red));
    let first = slot(live, &tagged[0].strategy);
    assert!(first.keywords.is_some());
    assert!(Arc::ptr_eq(&first, &pending_slot.await.unwrap()));
    let sibling = slot(live, &tagged[1].strategy);
    assert!(!Arc::ptr_eq(&first, &sibling));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let marker = &catalog.models[catalog.id_index["a"]];
    release(live, marker);
    Admission::default().admit(live, &catalog, marker).unwrap();
    let replacement = live.registration.published.load_full();
    let refreshed = &replacement.complexity.entries["smart"];
    assert!(Arc::ptr_eq(&sibling, &slot(live, &refreshed[0].strategy)));
    assert!(!Arc::ptr_eq(&first, &slot(live, &refreshed[1].strategy)));
}
