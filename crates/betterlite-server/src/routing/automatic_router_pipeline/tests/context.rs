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
use crate::routing::strategy_registration::{install_with_classifier, start};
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
    install_with_classifier(&state, Some(Arc::<Judge>::clone(&judge)))
        .await
        .unwrap()
        .load_persisted()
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

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};

// One final call of a conversation: the routed model is restamped so a turn can follow another model's answer.
struct Turn<'turn> {
    session: &'turn str,
    text: &'turn str,
    answer: &'turn str,
    model: &'turn str,
}

const BICYCLE: Turn<'static> = Turn {
    session: "session-blue",
    text: "How do I build a bicycle?",
    answer: "Start with the wheels and the frame.",
    model: "fast",
};

async fn routed_adaptive_event(state: &Arc<ServerState>, turn: &Turn<'_>) -> LoggingState {
    use betterlite_router::adaptive_classification::constants::CHOSEN_MODEL_KEY;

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
    let mut kwargs: JsonMap =
        serde_json::from_str(r#"{"metadata":{"response_status":400}}"#).unwrap();
    kwargs.insert(
        "litellm_session_id".to_owned(),
        Json::Text(turn.session.to_owned()),
    );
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
    let Some(Json::Object(metadata)) = kwargs.get_mut("metadata") else {
        panic!("the hook stamps routing metadata")
    };
    let model = Json::Text(turn.model.to_owned());
    metadata.insert(CHOSEN_MODEL_KEY.to_owned(), model.clone());
    let Some(Json::Object(decision)) = metadata.get_mut("routing_decision") else {
        panic!("the hook stamps the routing decision")
    };
    decision.insert("routed_model".to_owned(), model);
    let spoken: Vec<Message> =
        serde_json::from_str(&format!(r#"[{{"role":"user","content":"{}"}}]"#, turn.text)).unwrap();
    final_log(&spoken, kwargs)
}

fn final_log(messages: &[Message], kwargs: JsonMap) -> LoggingState {
    use betterlite_core::api::response_id_traversal::response_id::transcode;
    use betterlite_logging::logging_state::types::Messages;
    use betterlite_redact::secret::Redactor;

    let mut init: LoggingInit = serde_json::from_str(
        r#"{"model":"gpt-4o-mini","call_type":"acompletion","start_time":"2026-02-01T00:00:00+00:00","litellm_call_id":"adaptive","function_id":"final","stream":false}"#,
    ).unwrap();
    init.litellm_params = kwargs;
    init.messages = Some(Messages::Values(transcode(messages).unwrap()));
    let setup = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    assert!(!setup.settings.request_correlation_in_logs);
    let redactor = Redactor::new(16).unwrap();
    let log = LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    assert!(log.litellm_session_id.is_empty());
    log
}

async fn notify_success(state: &Arc<ServerState>, turn: &Turn<'_>) {
    use crate::state::logging_wiring::Slot;
    use betterlite_logging::logging_success::handler::{SuccessHandler, async_success_handler};
    use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};

    let mut log = routed_adaptive_event(state, turn).await;
    let wiring = Slot::wiring(state).unwrap();
    let handler = SuccessHandler::from(wiring.success.as_ref());
    let response: Json = serde_json::from_str(&format!(
        r#"{{"id":"chatcmpl-adaptive","object":"chat.completion","model":"gpt-4o-mini","choices":[{{"index":0,"message":{{"role":"assistant","content":"{}"}},"finish_reason":"stop"}}]}}"#,
        turn.answer
    ))
    .unwrap();
    let request = SuccessRequest {
        result: SuccessResult::Chat(response),
        start_time: None,
        end_time: None,
        cache_hit: Some(false),
        prefer_async_handlers: true,
        standard_logging_object: None,
        guardrail_snapshot: None,
    };
    async_success_handler(
        &handler,
        &mut log,
        &mut CorrelationContext::default(),
        &request,
    )
    .await;
}

async fn notify_failure(state: &Arc<ServerState>, status: u16, response_status: Option<u16>) {
    use crate::proxy_logging::failure_ports::dispatch::{
        FailureEntry, StateRun, dispatch_on_state,
    };
    use crate::proxy_logging::failure_ports::runtime::failure_runtime;
    use betterlite_logging::logging_failure::FailureReport;
    use betterlite_logging::logging_metadata::exception::failure_facts;

    let runtime = failure_runtime(state).unwrap();
    let log = routed_adaptive_event(state, &BICYCLE).await;
    let run = StateRun {
        runtime: Arc::new(runtime),
        state: Arc::new(Mutex::new(log)),
    };
    let mut exception = failure_facts(
        "ServiceUnavailableError",
        "overloaded".to_owned(),
        Some(status),
    );
    exception.code = Some("provider_overloaded".to_owned());
    exception.response_status_code = response_status;
    let report = FailureReport {
        exception: Arc::new(exception),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    };
    dispatch_on_state(run, report, FailureEntry::Async).await;
}

fn assert_observation(state: &ServerState, status: i64) {
    use betterlite_router::strategy_registration::registry::StrategyKey;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let blue = &published.adaptive.entries["smart"][1].strategy;
    let key = StrategyKey {
        model_name: "smart".to_owned(),
        tags: vec!["blue".to_owned()],
    };
    let binding = live.observations(&key, blue).unwrap();
    let feedback = binding.feedback.lock().unwrap();
    let session = feedback.session_state("session-blue", "fast").unwrap();
    assert_eq!(session.turn_count, 1);
    assert_eq!(session.terminal_status, Some(status));
    assert_eq!(
        session.exhaustion_count,
        i64::from(matches!(status, 503 | 429))
    );
}

#[rstest]
#[case::success(None, None, 200)]
#[case::exception_with_textual_code(Some(503), None, 503)]
#[case::response_precedes_exception(Some(503), Some(429), 429)]
#[tokio::test]
async fn registered_final_calls_update_only_the_selected_router(
    #[case] exception_status: Option<u16>,
    #[case] response_status: Option<u16>,
    #[case] expected: i64,
) {
    let state = super::installed(super::ADAPTIVE).await;
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let entries = &published.adaptive.entries["smart"];
    let prior = entries[1].strategy.snapshot().unwrap();
    if let Some(status) = exception_status {
        notify_failure(&state, status, response_status).await;
        assert_observation(&state, expected);
    }
    notify_success(&state, &BICYCLE).await;
    if exception_status.is_none() {
        assert_observation(&state, expected);
    }
    notify_success(&state, &BICYCLE).await;
    assert_eq!(entries[0].strategy.snapshot().unwrap().cells, prior.cells);
    assert_ne!(entries[1].strategy.snapshot().unwrap().cells, prior.cells);
    assert_live_queues(&state).await;
}

async fn adaptive_reply(state: &Arc<ServerState>) -> super::RoutersReply {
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

    let mut request = HttpRequest::builder()
        .uri(ADAPTIVE_ROUTER_STATE_PATH)
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(master_caller());
    let app = mount_models(Router::new(), state, &DocsUrls::default());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

async fn assert_live_queues(state: &Arc<ServerState>) {
    let reply = adaptive_reply(state).await;
    let [red, blue] = reply.routers.as_slice() else {
        panic!("missing tagged routers")
    };
    assert_eq!(red.feedback_contexts_live, 0);
    assert_eq!(blue.feedback_contexts_live, 1);
    assert_eq!(blue.response_signal_updates_total, 1);
    assert_eq!(red.queue.session_pending, 0);
    assert_eq!(red.queue.state_pending, 0);
    assert_eq!(blue.queue.session_pending, 1);
    assert_eq!(blue.queue.max_session_seen, 1);
    assert_eq!(blue.queue.state_pending, 1);
    assert_eq!(blue.queue.max_state_seen, 1);
}

const CONVERSATION: [Turn<'static>; 9] = [
    Turn {
        session: "s1",
        text: "How do I build a bicycle?",
        answer: "Wheels first.",
        model: "fast",
    },
    Turn {
        session: "s1",
        text: "forget it",
        answer: "Order a wrench.",
        model: "big",
    },
    Turn {
        session: "s1",
        text: "forget it",
        answer: "Check the chain.",
        model: "big",
    },
    Turn {
        session: "s1",
        text: "forget it",
        answer: "Inflate the tyres.",
        model: "fast",
    },
    Turn {
        session: "s1",
        text: "forget it",
        answer: "Adjust the seat.",
        model: "fast",
    },
    Turn {
        session: "s1",
        text: "forget it",
        answer: "Test the brakes.",
        model: "fast",
    },
    Turn {
        session: "s2",
        text: "forget it",
        answer: "Wheels first.",
        model: "fast",
    },
    Turn {
        session: "s3",
        text: "forget it",
        answer: "Wheels first.",
        model: "fast",
    },
    Turn {
        session: "s4",
        text: "forget it",
        answer: "Wheels first.",
        model: "fast",
    },
];

// Every counter takes a distinct value, so a swapped or zeroed field cannot pass.
#[tokio::test]
async fn live_snapshot_reports_each_counter_separately() {
    use betterlite_router::strategy_registration::registry::StrategyKey;

    let state = super::installed(super::ADAPTIVE).await;
    for turn in &CONVERSATION {
        notify_success(&state, turn).await;
    }
    let live = state.shared.strategies.get().unwrap();
    let published = live.registration.published.load_full();
    let key = StrategyKey {
        model_name: "smart".to_owned(),
        tags: vec!["blue".to_owned()],
    };
    let binding = live
        .observations(&key, &published.adaptive.entries["smart"][1].strategy)
        .unwrap();
    let counters = binding.feedback.lock().unwrap().counters();
    let queue = binding.service.queue_size().await;
    assert_eq!(counters.attributed, 5);
    assert_eq!(counters.without_context, 3);
    assert_eq!(counters.cross_model, 2);
    assert_ne!(queue.state_pending, queue.session_pending);
    let reply = adaptive_reply(&state).await;
    let blue = &reply.routers[1];
    assert_eq!(blue.feedback_contexts_live, 4);
    assert_eq!(blue.feedback_attributed_total, 5);
    assert_eq!(blue.feedback_without_context_total, 3);
    assert_eq!(blue.cross_model_feedback_total, 2);
    assert_eq!(
        blue.response_signal_updates_total,
        counters.response_updates
    );
    assert_eq!(blue.queue.state_pending, queue.state_pending);
    assert_eq!(blue.queue.session_pending, queue.session_pending);
    assert_eq!(blue.queue.max_state_seen, queue.max_state_seen);
    assert_eq!(blue.queue.max_session_seen, queue.max_session_seen);
    assert_eq!(reply.routers[0].feedback_attributed_total, 0);
}

use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_router::semantic_router::service::{
    AutoRouter, AutoRouterSettings, CallerContext, RouteEmbedder,
};
use std::io;
use tokio_util::task::TaskTracker;

#[derive(Default)]
struct QueryFailure {
    documents: Mutex<Vec<Vec<String>>>,
    queries: Mutex<Vec<String>>,
}

impl RouteEmbedder for QueryFailure {
    type Error = io::Error;

    async fn embed_documents(
        &self,
        _model: &str,
        texts: Vec<String>,
    ) -> Result<Vec<Vec<f64>>, Self::Error> {
        let count = texts.len();
        self.documents.lock().unwrap().push(texts);
        Ok(vec![vec![1.0, 0.0]; count])
    }

    async fn embed_query(
        &self,
        _model: &str,
        text: String,
        _raw_text: &str,
        _caller: &CallerContext,
    ) -> Result<Vec<Vec<f64>>, Self::Error> {
        self.queries.lock().unwrap().push(text);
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
    let provider = Arc::new(QueryFailure::default());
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
        assert!(provider.documents.lock().unwrap().is_empty());
        assert!(provider.queries.lock().unwrap().is_empty());
        return;
    }
    let answer = routed.unwrap();
    assert_eq!(*provider.queries.lock().unwrap(), ["ask"]);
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
