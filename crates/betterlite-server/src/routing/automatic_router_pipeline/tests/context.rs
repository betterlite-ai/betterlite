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
        on_decision: None,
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
    let input = agent_task(current);
    let answer = route(
        &state,
        Surface::Responses,
        None,
        Some(&input),
        &Health(false),
    )
    .await
    .unwrap();
    assert_eq!(answer.model, "fast");
    let Json::List(items) = input else {
        panic!("missing items")
    };
    assert_eq!(
        *judge.0.lock().unwrap(),
        [current.then(|| items[0].clone())]
    );
}

fn agent_task(current: bool) -> Json {
    let encrypted: Json = serde_json::from_str(
        r#"{"type":"agent_message","content":[
        {"type":"input_text","text":"Investigate this issue."},
        {"type":"encrypted_content","encrypted_content":"opaque"}
    ]}"#,
    )
    .unwrap();
    let mut items = vec![encrypted];
    if !current {
        items.push(
            serde_json::from_str(r#"{"role":"user","content":"Explain the answer."}"#).unwrap(),
        );
    }
    Json::List(items)
}

#[tokio::test]
async fn keyword_indexes_follow_tagged_instances() {
    use crate::routing::automatic_router_pipeline::resources::slot;
    use crate::routing::strategy_registration::catalog::{Admission, release};

    let state = super::installed(r#"[
        {"model_name":"smart","model_info":{"id":"a"},"litellm_params":{"model":"auto_router/complexity_router","tags":["red"],
            "complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"},"semantic_keyword_matching":true,
                "embedding_model":"openai/text-embedding-3-small","keyword_tier_rules":[{"keywords":["bill"],"tier":"SIMPLE"}]}}},
        {"model_name":"smart","model_info":{"id":"b"},"litellm_params":{"model":"auto_router/complexity_router","tags":["blue"],
            "complexity_router_config":{"tiers":{"SIMPLE":"fast","MEDIUM":"big"},"semantic_keyword_matching":true,
                "embedding_model":"openai/text-embedding-3-small","keyword_tier_rules":[{"keywords":["code"],"tier":"MEDIUM"}]}}},
        {"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini"}},
        {"model_name":"big","litellm_params":{"model":"openai/gpt-4o"}}
    ]"#).await;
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

async fn routed_adaptive_event(state: &Arc<ServerState>) -> Arc<LoggerEvent> {
    let router = state.shared.router.get().unwrap();
    let service = ServerHook {
        state,
        router: &router,
        caller: None,
        eligibility: &Health(false),
        surface: Surface::Chat,
        compaction: None,
        model_hop_armed: false,
        on_decision: None,
        deadline: Instant::now() + Duration::from_secs(2),
    };
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"How do I build a bicycle?"}]"#).unwrap();
    let mut request = Request::default();
    request.tags.push("blue".to_owned());
    let mut kwargs = JsonMap::new();
    let call = HookCall {
        model: "smart",
        messages: Some(&messages),
        request: &request,
        request_kwargs: &mut kwargs,
        input: None,
        specific_deployment: false,
    };
    let selected = service
        .hook(call, None, &mut StdRng::seed_from_u64(42))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.model, "fast");
    let Json::Object(metadata) = kwargs.shift_remove("metadata").unwrap() else {
        panic!("no routing stamp")
    };
    final_event(&messages, metadata)
}

fn final_event(messages: &[Message], metadata: JsonMap) -> Arc<LoggerEvent> {
    use crate::routing::prompt_affinity::tests::{event, payload};
    use betterlite_core::api::response_id_traversal::response_id::transcode;
    let mut log = payload();
    log.session_id = "session-blue".to_owned();
    log.messages = Some(transcode(messages).unwrap());
    log.response = Some(
        serde_json::from_str(
            r#"{"choices":[{"message":{"content":"Start with the wheels and the frame."}}]}"#,
        )
        .unwrap(),
    );
    let mut final_call = event(log);
    Arc::make_mut(&mut final_call).litellm_metadata = Arc::new(metadata);
    final_call
}

use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::phases::CallbackPhase;

async fn notify_final(state: &Arc<ServerState>, phase: CallbackPhase) {
    let event = routed_adaptive_event(state).await;
    let loggers = state.shared.callbacks.read().unwrap().loggers(phase);
    let hooks: Vec<_> = loggers
        .iter()
        .filter(|logger| logger.callback_name() == "AdaptiveRouterPostCallHook")
        .collect();
    let [hook] = hooks.as_slice() else {
        panic!("expected exactly one adaptive callback")
    };
    match phase {
        CallbackPhase::Success => hook.async_log_success_event(event).await.unwrap(),
        CallbackPhase::Failure => hook.async_log_failure_event(event).await.unwrap(),
        CallbackPhase::Input | CallbackPhase::Stream | CallbackPhase::Service => {
            panic!("a final event is required")
        }
    }
}

#[rstest]
#[case::success(CallbackPhase::Success)]
#[case::failure(CallbackPhase::Failure)]
#[tokio::test]
async fn registered_final_calls_update_only_the_selected_router(#[case] phase: CallbackPhase) {
    use crate::app::admin::models::mount_models;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request as HttpRequest,
    };
    use betterlite_openapi::docs_settings::DocsUrls;
    use betterlite_server_base::auth_context::testing::master_caller;
    use betterlite_server_ops::root_routes::ADAPTIVE_ROUTER_STATE_PATH;
    use tower::ServiceExt as _;

    let state = super::installed(super::ADAPTIVE).await;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let entries = &published.adaptive.entries["smart"];
    let prior = entries[1].strategy.snapshot().unwrap();
    notify_final(&state, phase).await;
    notify_final(&state, CallbackPhase::Success).await;
    assert_eq!(entries[0].strategy.snapshot().unwrap().cells, prior.cells);
    assert_ne!(entries[1].strategy.snapshot().unwrap().cells, prior.cells);
    let mut request = HttpRequest::builder()
        .uri(ADAPTIVE_ROUTER_STATE_PATH)
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(master_caller());
    let app = mount_models(Router::new(), &state, &DocsUrls::default());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: super::RoutersReply = serde_json::from_slice(&body).unwrap();
    let [red, blue] = reply.routers.as_slice() else {
        panic!("missing tagged routers")
    };
    assert_eq!(red.feedback_contexts_live, 0);
    assert_eq!(blue.feedback_contexts_live, 1);
    assert_eq!(blue.response_signal_updates_total, 1);
}

use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_router::semantic_router::service::{
    AutoRouter, AutoRouterSettings, CallerContext, RouteEmbedder,
};
use std::io;
use tokio_util::task::TaskTracker;

struct QueryFailure(Mutex<Vec<String>>);

impl RouteEmbedder for QueryFailure {
    type Error = io::Error;

    async fn embed_documents(
        &self,
        _model: &str,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f64>>, Self::Error> {
        Ok(vec![vec![1.0, 0.0]; texts.len()])
    }

    async fn embed_query(
        &self,
        _model: &str,
        text: String,
        _raw_text: &str,
        _caller: &CallerContext,
    ) -> Result<Vec<Vec<f64>>, Self::Error> {
        self.0.lock().unwrap().push(text);
        Err(io::Error::other("query rejected"))
    }
}

fn query_router(provider: Arc<QueryFailure>) -> AutoRouter<QueryFailure> {
    AutoRouter::new(
        AutoRouterSettings {
            config_path: None,
            config_json: Some(r#"{"routes":[{"name":"code","utterances":["ask"]}]}"#.to_owned()),
            default_model: "fallback".to_owned(),
            embedding_model: "embed".to_owned(),
            max_input_chars: None,
        },
        provider,
        TaskTracker::new(),
    )
    .unwrap()
}

#[rstest]
#[case::query_failure(Surface::Chat, true)]
#[case::instructions_without_input(Surface::Responses, false)]
#[tokio::test]
async fn semantic_query_failure_keeps_messages_and_uses_default(
    #[case] surface: Surface,
    #[case] conversation: bool,
) {
    use crate::routing::automatic_router_pipeline::semantic_response;
    let provider = Arc::new(QueryFailure(Mutex::new(Vec::new())));
    let router = query_router(Arc::clone(&provider));
    let state = super::installed(MODELS).await;
    let live = state.shared.router.get().unwrap();
    let service = super::cache_host::hook(&state, &live, surface, None);
    let rows: Vec<Message> = serde_json::from_str(r#"[{"role":"user","content":"ask"}]"#).unwrap();
    let call = HookCall {
        model: "smart",
        messages: conversation.then_some(rows.as_slice()),
        input: None,
        request: &Request::default(),
        specific_deployment: false,
        request_kwargs: &mut JsonMap::from([(
            "instructions".to_owned(),
            Json::Text("Be brief".to_owned()),
        )]),
    };
    let routed = semantic_response(&service, &router, &call, PrivacyContext::default())
        .await
        .unwrap();
    if !conversation {
        assert!(routed.is_none());
        assert!(provider.0.lock().unwrap().is_empty());
        return;
    }
    let answer = routed.unwrap();
    assert_eq!(*provider.0.lock().unwrap(), ["ask"]);
    assert_eq!(answer.model, "fallback");
    assert_eq!(answer.messages, Some(rows));
    assert_eq!(answer.routing_decision, None);
}

#[tokio::test]
async fn invalid_encrypted_item_preserves_the_resolver_error() {
    use crate::routing::automatic_router_pipeline::messages::{ClassificationError, item};
    use crate::routing::classifier_context::RequestMessagesError;
    let state = super::installed(MODELS).await;
    let live = state.shared.router.get().unwrap();
    let service = super::cache_host::hook(&state, &live, Surface::Responses, None);
    let error = item(&service, &Json::Bool(false)).unwrap_err();
    assert!(matches!(
        error,
        ClassificationError::Messages(RequestMessagesError::ResponsesInput(_))
    ));
}
