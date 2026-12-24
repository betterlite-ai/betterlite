#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_guardrails::decision_model_guard::call::{DecisionCall, Route};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::openai::DecisionQuestion;
use betterlite_models::judge_primitives::target::JudgeVia;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_server_guardrails::guardrail_dispatch::decisions::GuardDecisions;
use betterlite_server_guardrails::guardrail_dispatch::decisions::error::GuardDecisionsError;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use betterlite_server_guardrails::guardrail_dispatch::vendor_hook::VendorHook as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::error::DecideFault;
use crate::app::guardrails::policy_tools::start;
use crate::app::guardrails::policy_tools::tests::install;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const FLAGGED: &str = r#"{"model":"jev-oracle","answers":[{"type":"predicate","name":"risk","probability":0.9}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}"#;
const FLAGGED_ANSWERS: &str = r#"[{"type":"predicate","name":"risk","probability":0.9}]"#;
const PROVIDER_FAILURE: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;
const QUESTIONS: &str = r#"[{"type":"predicate","name":"risk","instructions":"review"}]"#;
const INPUT: &str = "The sky is blue.";
const IDLE: &str = "127.0.0.1:9";

// router_settings retries twice, so only the guardrail's own num_retries 0 keeps a failure to one upstream call
fn config(upstream: &str) -> String {
    format!(
        "model_list:\n  - model_name: decider\n    litellm_params:\n      model: openai/jev-oracle\n      api_base: http://{upstream}\n      api_key: oracle-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 2\nguardrails:\n  - guardrail_name: guard-decisions\n    litellm_params:\n      guardrail: decision_model\n      mode: pre_call\n      decision_model: decider\n      checks:\n        - {{name: risk, instructions: review}}\n"
    )
}

// the loader, the chat executor and the shared state read one environment, as the server's start does
fn server(source: &str, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

fn filled(state: &ServerState) -> Arc<dyn GuardDecisions> {
    Arc::clone(state.shared.guardrails.classes.decisions().get().unwrap())
}

fn questions() -> Vec<DecisionQuestion> {
    serde_json::from_str(QUESTIONS).unwrap()
}

#[tokio::test]
async fn decisions_start_fills_the_slot_once() {
    let state = server(&config(IDLE), BTreeMap::new());
    assert!(state.shared.guardrails.classes.decisions().get().is_none());
    start(&state).await;
    let first = filled(&state);
    start(&state).await;
    assert!(addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&filled(&state))));
}

#[tokio::test]
async fn decisions_start_leaves_the_slot_empty_without_the_router_calls() {
    let mut bare = Arc::into_inner(server(&config(IDLE), BTreeMap::new())).unwrap();
    // router_calls needs the routing runtime, so it fails at start
    bare.token_limits = None;
    let state = Arc::new(bare);
    start(&state).await;
    let classes = &state.shared.guardrails.classes;
    assert!(classes.decisions().get().is_none());
    assert!(classes.completion().0.get().is_some());
}

#[rstest]
#[case::deployment("decider", true, JudgeVia::Router)]
#[case::provider_model("openai/jev-oracle", true, JudgeVia::Sdk)]
#[case::unknown_name("unknown-decider", true, JudgeVia::Nothing)]
#[case::deployment_before_the_router("decider", false, JudgeVia::Nothing)]
#[case::provider_model_before_the_router("openai/jev-oracle", false, JudgeVia::Sdk)]
#[tokio::test]
async fn decisions_judge_target_reads_the_router_on_each_call(
    #[case] model: &str,
    #[case] loaded: bool,
    #[case] expected: JudgeVia,
) {
    let state = server(&config(IDLE), BTreeMap::new());
    start(&state).await;
    if loaded {
        install(&state);
    }
    assert_eq!(filled(&state).judge_target(model), expected);
}

#[tokio::test]
async fn decisions_router_call_reaches_the_deployment_once() {
    let mock = upstream("200 OK", FLAGGED);
    let state = server(&config(&mock.address.to_string()), BTreeMap::new());
    install(&state);
    start(&state).await;
    let asked = questions();
    let call = DecisionCall {
        route: Route::Router { fallbacks: [] },
        model: "decider",
        input: INPUT,
        questions: &asked,
        num_retries: 0,
        timeout: Some(30.0_f64),
    };
    let DecisionsOutput::OpenAi(response) = filled(&state).decide(call).await.unwrap() else {
        panic!("the router's adecisions answered the System One format");
    };
    assert_eq!(response.model, "jev-oracle");
    assert_eq!(
        serde_json::to_string(&response.answers).unwrap(),
        FLAGGED_ANSWERS
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer oracle-key"), "{head}");
    assert!(
        sent.body.contains(r#""model":"jev-oracle""#),
        "{}",
        sent.body
    );
    assert!(sent.body.contains(r#""name":"risk""#), "{}", sent.body);
}

#[tokio::test]
async fn decisions_router_500_answers_upstream_after_one_request() {
    let mock = upstream("500 Internal Server Error", PROVIDER_FAILURE);
    let state = server(&config(&mock.address.to_string()), BTreeMap::new());
    install(&state);
    start(&state).await;
    let asked = questions();
    let call = DecisionCall {
        route: Route::Router { fallbacks: [] },
        model: "decider",
        input: INPUT,
        questions: &asked,
        num_retries: 0,
        timeout: Some(5.0_f64),
    };
    let Err(GuardDecisionsError::Upstream { source }) = filled(&state).decide(call).await else {
        panic!("the provider's 500 answered a decision");
    };
    let Some(DecideFault::Router(GenericError::Failed(failure))) =
        source.downcast_ref::<DecideFault>()
    else {
        panic!("the router's failure is not the cause: {source}");
    };
    let FailureCause::Class(class) = &failure.cause else {
        panic!("the failure lost its error class");
    };
    // the fixture answers one request, so a retry would time out and end as a 408
    assert_eq!(class.metadata().status_code, 500);
    assert_eq!(mock.finish().unwrap().line, "POST /v1/decisions HTTP/1.1");
}

#[tokio::test]
async fn decisions_sdk_call_reaches_the_environment_base_without_the_router() {
    let mock = upstream("200 OK", FLAGGED);
    let environment = BTreeMap::from([
        (
            String::from("OPENAI_API_BASE"),
            format!("http://{}", mock.address),
        ),
        (String::from("OPENAI_API_KEY"), String::from("oracle-key")),
    ]);
    // the router's one deployment points at a closed port, so only the SDK call reaches the mock
    let state = server(&config(IDLE), environment);
    install(&state);
    start(&state).await;
    let asked = questions();
    let call = DecisionCall {
        route: Route::Sdk,
        model: "openai/jev-oracle",
        input: INPUT,
        questions: &asked,
        num_retries: 0,
        timeout: None,
    };
    let DecisionsOutput::OpenAi(response) = filled(&state).decide(call).await.unwrap() else {
        panic!("an OpenAI decisions request answered the System One format");
    };
    assert_eq!(response.model, "jev-oracle");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer oracle-key"), "{head}");
    assert!(
        sent.body.contains(r#""model":"jev-oracle""#),
        "{}",
        sent.body
    );
}

#[tokio::test]
async fn decisions_held_guardrail_blocks_a_flagged_request_through_the_slot() {
    let mock = upstream("200 OK", FLAGGED);
    let state = server(&config(&mock.address.to_string()), BTreeMap::new());
    install(&state);
    start_from_config(
        &state.shared.guardrails.runtime,
        &state.config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await;
    let live = state
        .shared
        .guardrails
        .classes
        .by_name("guard-decisions")
        .await
        .unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("the decision model guardrail is not a vendor hook");
    };
    let inputs: GuardrailApiInputs =
        serde_json::from_str(&format!(r#"{{"texts":["{INPUT}"]}}"#)).unwrap();
    let mut data: Object = serde_json::from_str(&format!(
        r#"{{"messages":[{{"role":"user","content":"{INPUT}"}}]}}"#
    ))
    .unwrap();
    let outcome = hook
        .apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = outcome else {
        panic!("the flagged check let the request through");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("flagged_checks"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            String::from("risk")
        )]))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    assert!(
        sent.body.contains(r#""model":"jev-oracle""#),
        "{}",
        sent.body
    );
}
