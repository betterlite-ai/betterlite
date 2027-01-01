use std::collections::BTreeMap;
use std::ptr;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::compaction_history::contracts::Surface;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityProbe, GroupEligibility,
};
use betterlite_router::cooldown_policy::failed_call::requested_model_group;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_server_management::python_hooks::PythonHooks;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{
    ANSWER_JSON, environment, hidden_model_id, json_request, object_fields, response_body,
    router_completion, state_from,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::chat_target::tests::{Delivery, delivery};
use crate::app::inference::router_completion::pre_routing::{DecisionObserver, surface_for};
use crate::app::inference::router_routing::failure::router_failure;
use crate::auth_context::testing::caller_through_key_stage;
use crate::messages_call::MessagesCallError;
use crate::routes::chat::call_hooks::tests::posted;
use crate::routing::strategy_registration::start;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;

const JSON_TYPE: (&str, &str) = ("content-type", "application/json");
const FAILED: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;
const COMPACTED: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const NOWHERE: &str = "127.0.0.1:9";

const MARKERS: &str = "model_list:
  - model_name: smart
    model_info: {id: smart-id}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers:
          SIMPLE: [{model_name: fast, litellm_params: {max_tokens: 64}}]
          MEDIUM: [{model_name: fast, litellm_params: {max_tokens: 64}}]
          COMPLEX: [{model_name: fast, litellm_params: {max_tokens: 64}}]
          REASONING: strong
        context_compaction: {model: compactor, trigger_ratio: 0.5, max_tokens: 512}
  - model_name: member
    model_info: {id: member-id}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: fast, MEDIUM: strong}
  - model_name: bound
    model_info: {id: bound-id}
    litellm_params:
      model: auto_router/complexity_router
      complexity_router_config:
        tiers: {SIMPLE: strong, MEDIUM: strong, COMPLEX: strong, REASONING: strong}";

fn config(upstream: &str, settings: &str) -> String {
    format!(
        "{MARKERS}
  - model_name: fast
    model_info: {{id: fast-id}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: strong
    model_info: {{id: strong-id}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: backup
    model_info: {{id: backup-id}}
    litellm_params: {{model: openai/gpt-4.1, api_base: 'http://{upstream}/v1', api_key: sk-test}}
  - model_name: compactor
    model_info: {{id: compactor-id}}
    litellm_params: {{model: anthropic/claude-sonnet-4-6, api_base: 'http://{upstream}/v1', api_key: sk-test}}
router_settings:
  routing_strategy: simple-shuffle
{settings}"
    )
}

// the proxy's state over the config, with the tiered router installed
async fn tiered(upstream: &str, settings: &str) -> Arc<ServerState> {
    let state = state_from(&config(upstream, settings), &environment());
    install_tiers(&state);
    start(&state).await.unwrap();
    state
}

// the booted proxy's routes over the tiered router, with the strategy registration its lifespan starts
async fn booted(upstream: &str, settings: &str) -> (Router, Arc<ServerState>) {
    let loaded = ConfigLoader {
        lookup: environment(),
    }
    .load(&config(upstream, settings))
    .unwrap();
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    let shared = shared_from_process(&loaded, &executor, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, state) = application(&loaded, executor, shared, &TaskTracker::new())
        .await
        .unwrap();
    install_tiers(&state);
    start(&state).await.unwrap();
    (app, state)
}

// the router from the config, the fast tier's small window and the member marker's team
fn install_tiers(state: &ServerState) {
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // betterlite-config declares no model_info token-limit or member keys, so the test hands the rows their values here
    for entry in &mut parts.entries {
        if matches!(entry.model_name.as_str(), "smart" | "fast") {
            entry.model_info.insert(
                String::from("max_input_tokens"),
                Json::Number(Number::from(1_200_u32)),
            );
            entry.model_info.insert(
                String::from("max_output_tokens"),
                Json::Number(Number::from(200_u32)),
            );
        }
        if entry.model_name == "member" {
            entry
                .model_info
                .insert(String::from("member_auto_router"), Json::Bool(true));
            entry
                .model_info
                .insert(String::from("team_id"), Json::Text(String::from("team-a")));
        }
    }
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

// the last attempt's metadata on the call's logging object, with the model group x-litellm-model-group reads from it
fn logged(handle: &LoggingHandle) -> (Option<String>, JsonObject) {
    let state = handle.state.lock().unwrap();
    let group = requested_model_group(&state.litellm_params);
    (
        group,
        object_fields(&state.litellm_params["metadata"]).clone(),
    )
}

fn answers(replies: &[(&str, &str)]) -> Vec<Vec<u8>> {
    replies
        .iter()
        .map(|(status, body)| reply(status, &[JSON_TYPE], body))
        .collect()
}

#[tokio::test]
async fn pre_routing_preview_shares_the_completion_health_probe() {
    let state = tiered(NOWHERE, "").await;
    let built = router_completion(&state).unwrap();
    assert!(ptr::addr_eq(
        Arc::as_ptr(&built.eligibility),
        Arc::as_ptr(&built.completion.parts.routing),
    ));
    let health: &dyn GroupEligibility = built.eligibility.as_ref();
    let mut request = json_request(r#"{"model":"fast"}"#);
    let probe = EligibilityProbe {
        model_group: "fast",
        messages: None,
        input: None,
        request_kwargs: &mut request,
        health_check_probe: true,
    };
    assert!(health.can_serve(probe).await.unwrap());
}

#[tokio::test]
async fn pre_routing_sends_the_call_to_the_tier_with_its_pinned_params() {
    let upstream = serve_each(answers(&[("200 OK", ANSWER_JSON)])).unwrap();
    let (app, _state) = booted(&upstream.address.to_string(), "").await;
    let body =
        r#"{"model":"smart","messages":[{"role":"user","content":"hello"}],"max_tokens":500}"#;
    let response = app
        .oneshot(posted("/v1/chat/completions", body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // x-litellm-model-id and x-litellm-model-name carry the tier, x-litellm-model-group the marker the caller asked for
    let headers = response.headers();
    assert_eq!(headers["x-litellm-model-group"], "smart");
    assert_eq!(headers["x-litellm-model-name"], "openai/gpt-4o-mini");
    assert_eq!(headers["x-litellm-model-id"], "fast-id");
    let calls = upstream.finish().unwrap();
    let [call] = calls.as_slice() else {
        panic!("the tier should be called once");
    };
    assert!(call.line.contains("/v1/chat/completions"), "{}", call.line);
    let provider = json_request(&call.body);
    assert_eq!(
        provider.get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
    assert_eq!(
        provider.get("max_tokens"),
        Some(&Json::Number(Number::from(64_u32)))
    );
}

#[rstest]
#[case::moderation(r#"{"input":"is this allowed?"}"#, Surface::Responses)]
#[case::no_input("{}", Surface::Chat)]
#[case::null_input(r#"{"input":null}"#, Surface::Chat)]
fn pre_routing_classifier_resolves_moderation_text_from_kwargs(
    #[case] args: &str,
    #[case] expected: Surface,
) {
    let request = Request {
        authority: Authority::default(),
        tags: Vec::new(),
        filter: false,
        compaction: false,
    };
    let mut kwargs = json_request(args);
    let call = HookCall {
        model: "smart",
        messages: None,
        input: None,
        specific_deployment: false,
        request_kwargs: &mut kwargs,
        request: &request,
    };
    assert_eq!(surface_for(&call), expected);
}

#[tokio::test]
async fn pre_routing_responses_resumes_the_opened_tiers_stream() {
    let cut = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"discarded\"}}\n\ndata: [DONE]\n\n";
    let backup = concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_b\",\"object\":\"response\",\"created_at\":1741476542,\"model\":\"gpt-4.1\",\"output\":[],\"parallel_tool_calls\":true,\"tools\":[],\"tool_choice\":\"auto\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"id\":\"resp_b\",\"object\":\"response\",\"created_at\":1741476542,\"status\":\"completed\",\"model\":\"gpt-4.1\",\"output\":[],\"parallel_tool_calls\":true,\"tools\":[],\"tool_choice\":\"auto\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}}}\n\n",
        "data: [DONE]\n\n"
    );
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve_each(vec![
        reply("200 OK", &headers, cut),
        reply("200 OK", &headers, backup),
    ])
    .unwrap();
    let settings = "  num_retries: 0\n  fallbacks: [{fast: [backup]}]\n";
    let (app, _state) = booted(&upstream.address.to_string(), settings).await;
    let body = r#"{"model":"smart","input":"hello","stream":true}"#;
    let response = app.oneshot(posted("/v1/responses", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    let frames = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let content = from_utf8(&frames).unwrap();
    assert!(content.contains("response.completed"));
    assert!(!content.contains("discarded"));
    let calls = upstream.finish().unwrap();
    let [first, next] = calls.as_slice() else {
        panic!("expected exactly one backup after the tier stream failed");
    };
    assert_eq!(
        json_request(&first.body)["model"],
        Json::Text(String::from("gpt-4o-mini"))
    );
    assert_eq!(
        json_request(&next.body)["model"],
        Json::Text(String::from("gpt-4.1"))
    );
}

#[tokio::test]
async fn pre_routing_responses_uses_the_failed_tiers_fallback() {
    let reply_body = r#"{"id":"resp_b","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4.1","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
    let upstream = serve_each(answers(&[
        ("500 Internal Server Error", FAILED),
        ("200 OK", reply_body),
    ]))
    .unwrap();
    // Only the tier has a fallback, so the HTTP attempt must pass its selection back to the walk.
    let settings = "  num_retries: 0\n  fallbacks: [{fast: [backup]}]\n";
    let (app, _state) = booted(&upstream.address.to_string(), settings).await;
    let body = r#"{"model":"smart","input":"hello","max_output_tokens":128}"#;
    let response = app.oneshot(posted("/v1/responses", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "backup-id");
    let calls = upstream.finish().unwrap();
    let [tier, backup] = calls.as_slice() else {
        panic!("expected the tier followed by its backup");
    };
    assert_eq!(tier.line, "POST /v1/responses HTTP/1.1");
    assert_eq!(backup.line, tier.line);
    let first = json_request(&tier.body);
    let second = json_request(&backup.body);
    assert_eq!(first["model"], Json::Text(String::from("gpt-4o-mini")));
    assert_eq!(
        first["max_output_tokens"],
        Json::Number(Number::from(64_u32))
    );
    assert_eq!(second["model"], Json::Text(String::from("gpt-4.1")));
    assert_eq!(
        second["max_output_tokens"],
        Json::Number(Number::from(128_u32))
    );
}

#[rstest]
#[tokio::test]
async fn pre_routing_without_an_answer_keeps_the_group_and_restores_the_callers_ceiling(
    #[values(false, true)] registered: bool,
) {
    let upstream = serve_each(answers(&[("200 OK", ANSWER_JSON)])).unwrap();
    let state = state_from(&config(&upstream.address.to_string(), ""), &environment());
    install_tiers(&state);
    if registered {
        start(&state).await.unwrap();
    }
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"strong","messages":[{"role":"user","content":"hi"}],"max_tokens":64,"metadata":{"_client_output_ceiling":{"max_tokens":500},"routing_decision":{"router_type":"complexity"}}}"#,
    );
    let handle = logging(0.0_f64);
    let answer = completion.acompletion(request, Some(&handle), None).await;
    let body = response_body(answer.unwrap());
    assert_eq!(hidden_model_id(&body), Some("strong-id"));
    // the hook's unrouted answer clears a decision no strategy made for this call
    let (group, metadata) = logged(&handle);
    assert_eq!(group.as_deref(), Some("strong"));
    assert_eq!(metadata.get("routing_decision"), None);
    assert_eq!(metadata.get("pre_routing_selected_model"), None);
    let calls = upstream.finish().unwrap();
    let [call] = calls.as_slice() else {
        panic!("the plain group should be called once");
    };
    let provider = json_request(&call.body);
    assert_eq!(
        provider.get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        provider.get("max_tokens"),
        Some(&Json::Number(Number::from(500_u32)))
    );
}

// the messages one provider call carried
fn turns(request: &RequestMap) -> Vec<Json> {
    let Some(Json::List(messages)) = request.get("messages") else {
        panic!("the provider call carries no messages");
    };
    messages.clone()
}

#[tokio::test]
async fn pre_routing_arms_once() {
    let upstream = serve_each(answers(&[
        ("200 OK", COMPACTED),
        ("500 Internal Server Error", FAILED),
        ("200 OK", ANSWER_JSON),
    ]))
    .unwrap();
    let state = tiered(&upstream.address.to_string(), "  num_retries: 1\n").await;
    let seen = delivery(&state);
    let passes = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&passes);
    let observer = DecisionObserver(Arc::new(move |model, count| {
        recorded.lock().unwrap().push((model.to_owned(), count));
    }));
    let completion = router_completion(&state).unwrap().completion;
    // four turns of about 400 tokens each against the tier's 1200 * 0.5 - 64 token budget
    let filler = "alpha ".repeat(400);
    let request = json_request(&format!(
        r#"{{"model":"smart","metadata":{{}},"messages":[{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]}}"#
    ));
    let handle = logging(0.0_f64);
    let answer = completion
        .acompletion(request, Some(&handle), None)
        .with_context(Context::current_with_value(observer))
        .await;
    let body = response_body(answer.unwrap());
    assert_eq!(
        object_fields(&body).get("id"),
        Some(&Json::Text(String::from("answer")))
    );
    assert_attempt_decisions(&passes.lock().unwrap());
    assert_retry_attribution(&seen, &handle);
    assert_compacted_calls(&upstream.finish().unwrap());
}

fn assert_attempt_decisions(decisions: &[(String, usize)]) {
    let attempts: Vec<_> = decisions
        .iter()
        .filter(|(model, _)| model == "smart")
        .map(|(_, count)| *count)
        .collect();
    assert_eq!(attempts, [1, 1]);
    assert!(
        decisions
            .iter()
            .all(|(model, count)| model == "smart" || *count == 0)
    );
}

fn assert_retry_attribution(seen: &Delivery, handle: &LoggingHandle) {
    // Only the failed tier call logs a failure attributed to its own decision.
    let events = seen.asynchronous.lock().unwrap();
    let [failed] = events.as_slice() else {
        panic!("only the failed tier call should log a failure");
    };
    assert_eq!(failed.payload.model_id.as_deref(), Some("fast-id"));
    let attributed = failed.payload.metadata.routing_decision.as_ref().unwrap();
    assert_eq!(
        object_fields(attributed).get("router_type"),
        Some(&Json::Text(String::from("complexity")))
    );
    drop(events);
    // the retry's own selection writes one decision in place of the first attempt's
    let (_, metadata) = logged(handle);
    let decision = object_fields(&metadata["routing_decision"]);
    assert_eq!(
        decision.get("router_type"),
        Some(&Json::Text(String::from("complexity")))
    );
}

fn assert_compacted_calls(calls: &[Captured]) {
    let [compactor, first, retry] = calls else {
        panic!("the upstream should see one compactor call and two tier calls");
    };
    assert!(
        compactor.line.contains("/v1/messages"),
        "{}",
        compactor.line
    );
    assert!(compactor.body.contains("alpha alpha"), "{}", compactor.body);
    assert!(
        first.line.contains("/v1/chat/completions"),
        "{}",
        first.line
    );
    assert!(first.body.contains("the summary"), "{}", first.body);
    assert!(first.body.contains("latest question"), "{}", first.body);
    assert!(!first.body.contains("alpha"), "{}", first.body);
    // the retry selects again and its arm finds the call already compacted, so it sends the same messages
    assert_eq!(
        turns(&json_request(&first.body)),
        turns(&json_request(&retry.body))
    );
    assert_eq!(
        json_request(&retry.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
}

#[tokio::test]
async fn pre_routing_rejection_reaches_the_caller() {
    let state = tiered(NOWHERE, "").await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"member","messages":[{"role":"user","content":"Refused."}],"metadata":{}}"#,
    );
    let Err(error) = completion.acompletion(request, None, None).await else {
        panic!("the member marker answered an anonymous caller");
    };
    assert!(
        matches!(error.class, ErrorClass::PermissionDenied(_)),
        "{:?}",
        error.class
    );
    let envelope = error.class.metadata();
    assert_eq!(envelope.status_code, 403);
    assert_eq!(envelope.error_type, WireField::Null);
    assert_eq!(envelope.param, WireField::Null);
    assert_eq!(envelope.code, "403");
    assert_eq!(error.failed_deployment_id, None);
    // the chat route's exception path keeps the 403 and no param, and its renderer types the status as the class carries none
    let MessagesCallError::Call(failure) = router_failure(error) else {
        panic!("the refusal is a call failure");
    };
    assert_eq!(failure.status, Some(403));
    assert_eq!(failure.error_type, None);
    assert_eq!(failure.param, None);
}

#[tokio::test]
async fn pre_routing_rejection_keeps_the_chat_error_envelope() {
    let (app, _state) = booted(NOWHERE, "  num_retries: 0\n").await;
    // A caller without a team fails the member marker's identity check before any database lookup.
    let caller = caller_through_key_stage(r#"{"user_id":"reader","user_role":"internal_user"}"#);
    let body = r#"{"model":"member","messages":[{"role":"user","content":"hello"}]}"#;
    let mut request = posted("/v1/chat/completions", body);
    request.extensions_mut().insert(caller);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let reply: Json = serde_json::from_slice(&bytes).unwrap();
    let error = object_fields(&object_fields(&reply)["error"]);
    assert_eq!(error["type"], Json::Text(String::from("permission_error")));
    assert_eq!(error["param"], Json::Null);
    assert_eq!(error["code"], Json::Text(String::from("403")));
}

// the failed tier's pick rides back to the walk, so the chain configured for the tier, not the marker, runs
#[tokio::test]
async fn pre_routing_fallback_follows_the_selected_tier() {
    let upstream = serve_each(answers(&[
        ("500 Internal Server Error", FAILED),
        ("200 OK", ANSWER_JSON),
    ]))
    .unwrap();
    let settings = "  num_retries: 0\n  fallbacks: [{fast: [backup]}]\n";
    let state = tiered(&upstream.address.to_string(), settings).await;
    let completion = router_completion(&state).unwrap().completion;
    let request = json_request(
        r#"{"model":"smart","messages":[{"role":"user","content":"hello"}],"metadata":{}}"#,
    );
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some("backup-id"));
    let calls = upstream.finish().unwrap();
    let [tier, backup] = calls.as_slice() else {
        panic!("the upstream should see the tier call and the fallback");
    };
    assert_eq!(
        json_request(&tier.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o-mini")))
    );
    assert_eq!(
        json_request(&backup.body).get("model"),
        Some(&Json::Text(String::from("gpt-4.1")))
    );
}

// a subagent call routes with the router its session is bound to, and once the bound router's tier fails the walk reads that router's chain
#[tokio::test]
async fn pre_routing_subagent_fallback_follows_the_bound_router() {
    let upstream = serve_each(answers(&[
        ("200 OK", ANSWER_JSON),
        ("500 Internal Server Error", FAILED),
        ("200 OK", ANSWER_JSON),
    ]))
    .unwrap();
    let settings = "  num_retries: 0\n  fallbacks: [{bound: [backup]}]\n";
    let state = tiered(&upstream.address.to_string(), settings).await;
    let completion = router_completion(&state).unwrap().completion;
    let parent = json_request(
        r#"{"model":"bound","messages":[{"role":"user","content":"hello"}],"metadata":{"user_api_key_hash":"hash-one"},"proxy_server_request":{"headers":{"x-claude-code-session-id":"session-1234"}}}"#,
    );
    let first = response_body(completion.acompletion(parent, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&first), Some("strong-id"));
    let subagent = json_request(
        r#"{"model":"smart","messages":[{"role":"user","content":"hello"}],"metadata":{"user_api_key_hash":"hash-one"},"proxy_server_request":{"headers":{"x-claude-code-session-id":"session-1234","x-claude-code-agent-id":"agent-1"}}}"#,
    );
    let body = response_body(completion.acompletion(subagent, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some("backup-id"));
    let calls = upstream.finish().unwrap();
    let [bound, tier, backup] = calls.as_slice() else {
        panic!("the upstream should see the bound call, the subagent's tier and its fallback");
    };
    assert_eq!(
        json_request(&bound.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        json_request(&tier.body).get("model"),
        Some(&Json::Text(String::from("gpt-4o")))
    );
    assert_eq!(
        json_request(&backup.body).get("model"),
        Some(&Json::Text(String::from("gpt-4.1")))
    );
}
