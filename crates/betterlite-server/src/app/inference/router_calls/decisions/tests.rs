#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_core::decisions::DecisionsArgs;
use betterlite_core::systemone::SystemOneArgs;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::{Extra, Json};
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;

use super::executors::{DecisionCall, DecisionsExecutor, decisions_executors, openai_decision};
use super::server_decisions;
use crate::app::inference::router_calls::router_calls;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const OPENAI_ANSWER: &str = r#"{"model":"jev-oracle","answers":[{"type":"predicate","name":"first","probability":0.9}],"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}"#;
const PROVIDER_FAILURE: &str = r#"{"error":{"message":"upstream broke","type":"server_error"}}"#;
const PREDICATE: &str = r#"[{"type":"predicate","name":"first","instructions":"Is it true?"}]"#;
const NOUL: &str = r#"{"first":{"type":"noul","instructions":"Is it true?"}}"#;
const ANSWERS: &str = r#"[{"type":"predicate","name":"first","probability":0.9}]"#;
const IDLE: &str = "127.0.0.1:9";

fn config(upstream: &str) -> String {
    format!(
        "model_list:\n  - model_name: decider\n    model_info:\n      id: decider-one\n    litellm_params:\n      model: openai/jev-oracle\n      api_base: http://{upstream}\n      api_key: oracle-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

fn state_from(source: &str) -> Arc<ServerState> {
    let variables = BTreeMap::new();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn installed(source: &str) -> Arc<ServerState> {
    let state = state_from(source);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn request(call_type: &str, text: &str) -> GenericRequest {
    GenericRequest {
        call_type: String::from(call_type),
        args: serde_json::from_str(text).unwrap(),
        logging: None,
        caller: None,
    }
}

fn executor(kind: DecisionCall) -> DecisionsExecutor {
    let state = state_from(&config(IDLE));
    DecisionsExecutor {
        decisions: Arc::new(server_decisions(&state).unwrap()),
        kind,
    }
}

fn answer_body(outcome: GenericOutcome) -> Json {
    let GenericOutcome::Json(body) = outcome else {
        panic!("the decisions call answered no JSON body");
    };
    body
}

fn field<'body>(body: &'body Json, key: &str) -> &'body Json {
    let Json::Object(fields) = body else {
        panic!("the decisions answer is not an object");
    };
    &fields[key]
}

#[tokio::test]
async fn decisions_router_call_sends_the_deployment_params_once() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let state = installed(&config(&mock.address.to_string()));
    let calls = router_calls(&state).unwrap();
    let args = format!(
        r#"{{"model":"decider","input":"The sky is blue.","questions":{PREDICATE},"num_retries":0}}"#
    );
    let outcome = calls
        .generic
        .generic_call(request("adecisions", &args))
        .await
        .unwrap();
    let response = openai_decision(outcome).unwrap();
    assert_eq!(response.model, "jev-oracle");
    assert_eq!(serde_json::to_string(&response.answers).unwrap(), ANSWERS);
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
async fn decisions_router_call_answers_the_systemone_response() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let state = installed(&config(&mock.address.to_string()));
    let calls = router_calls(&state).unwrap();
    let args = format!(
        r#"{{"model":"decider","state":"The sky is blue.","questions":{NOUL},"num_retries":0}}"#
    );
    let outcome = calls
        .generic
        .generic_call(request("asystemone", &args))
        .await
        .unwrap();
    let body = answer_body(outcome);
    let Json::Object(answers) = field(&body, "answers") else {
        panic!("a System One answer keys its answers by question");
    };
    assert_eq!(answers.keys().collect::<Vec<_>>(), ["first"]);
    assert_eq!(
        field(&body, "model"),
        &Json::Text(String::from("jev-oracle"))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    assert!(
        sent.body.contains(r#""model":"jev-oracle""#),
        "{}",
        sent.body
    );
}

#[tokio::test]
async fn decisions_router_call_fails_on_a_provider_500_after_one_call() {
    let mock = upstream("500 Internal Server Error", PROVIDER_FAILURE);
    let state = installed(&config(&mock.address.to_string()));
    let calls = router_calls(&state).unwrap();
    let args = format!(
        r#"{{"model":"decider","input":"The sky is blue.","questions":{PREDICATE},"num_retries":0}}"#
    );
    let answer = calls
        .generic
        .generic_call(request("adecisions", &args))
        .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("the provider's 500 answered a decision");
    };
    let FailureCause::Class(class) = &failure.cause else {
        panic!("the failure lost its error class");
    };
    assert_eq!(class.metadata().status_code, 500);
    assert_eq!(mock.finish().unwrap().line, "POST /v1/decisions HTTP/1.1");
}

#[tokio::test]
async fn decisions_client_sends_adecisions_without_a_router() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let state = state_from(&config(IDLE));
    let decisions = server_decisions(&state).unwrap();
    let args = DecisionsArgs {
        model: String::from("openai/jev-oracle"),
        input: Some(Json::Text(String::from("The sky is blue."))),
        questions: Some(json(PREDICATE)),
        safety_identifier: None,
        api_key: Some(SecretString::from(String::from("oracle-key"))),
        api_base: Some(format!("http://{}", mock.address)),
        timeout: Some(Duration::from_secs(30)),
        custom_llm_provider: None,
        extra_headers: None,
        kwargs: Extra::new(),
    };
    let output = Box::pin(decisions.send(args, None)).await.unwrap();
    let DecisionsOutput::OpenAi(response) = output else {
        panic!("an OpenAI request answered the System One format");
    };
    assert_eq!(response.model, "jev-oracle");
    assert_eq!(
        response.hidden_params.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/decisions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer oracle-key"), "{head}");
}

#[tokio::test]
async fn decisions_client_sends_asystemone_without_a_router() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let state = state_from(&config(IDLE));
    let decisions = server_decisions(&state).unwrap();
    let args = SystemOneArgs {
        model: String::from("openai/jev-oracle"),
        state: Some(Json::Text(String::from("The sky is blue."))),
        questions: Some(json(NOUL)),
        safety_identifier: None,
        api_key: Some(SecretString::from(String::from("oracle-key"))),
        api_base: Some(format!("http://{}", mock.address)),
        timeout: None,
        custom_llm_provider: None,
        extra_headers: None,
        kwargs: Extra::new(),
    };
    let response = Box::pin(decisions.send(args, None)).await.unwrap();
    assert_eq!(response.model.as_deref(), Some("jev-oracle"));
    assert_eq!(response.answers.keys().collect::<Vec<_>>(), ["first"]);
    assert_eq!(mock.finish().unwrap().line, "POST /v1/decisions HTTP/1.1");
}

#[tokio::test]
async fn decisions_executors_register_each_call_type_once() {
    let state = installed(&config(IDLE));
    let decisions = Arc::new(server_decisions(&state).unwrap());
    let executors = decisions_executors(&decisions);
    let names: Vec<&str> = executors
        .iter()
        .map(|(name, _executor)| name.as_str())
        .collect();
    assert_eq!(names, ["adecisions", "asystemone"]);
    GenericExecutors::new(executors).unwrap();
    let calls = router_calls(&state).unwrap();
    let stored = state.shared.router_calls.get().unwrap();
    assert!(Arc::ptr_eq(&calls.decisions, &stored.decisions));
    drop(calls);
    // RouterCalls.decisions and the two executors, whose one list the generic and single calls share
    assert_eq!(Arc::strong_count(&stored.decisions), 3);
}

#[tokio::test]
async fn decisions_executor_reads_every_named_argument() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let args = format!(
        r#"{{"model":"jev-oracle","input":"The sky is blue.","questions":{PREDICATE},"safety_identifier":"user-7","api_key":"direct-key","api_base":"http://{}","timeout":2.5,"custom_llm_provider":"openai","extra_headers":{{"x-trace":"seven"}}}}"#,
        mock.address
    );
    let outcome = executor(DecisionCall::Decisions)
        .call(request("adecisions", &args))
        .await
        .unwrap();
    assert_eq!(openai_decision(outcome).unwrap().model, "jev-oracle");
    let sent = mock.finish().unwrap();
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer direct-key"), "{head}");
    assert!(head.contains("x-trace: seven"), "{head}");
    assert!(
        sent.body.contains(r#""safety_identifier":"user-7""#),
        "{}",
        sent.body
    );
}

#[tokio::test]
async fn decisions_executor_keeps_other_keys_as_kwargs() {
    let mock = upstream("200 OK", OPENAI_ANSWER);
    let args = format!(
        r#"{{"model":"openai/jev-oracle","state":"The sky is blue.","questions":{NOUL},"api_key":"oracle-key","api_base":"http://{}"}}"#,
        mock.address
    );
    let outcome = executor(DecisionCall::Decisions)
        .call(request("adecisions", &args))
        .await
        .unwrap();
    let body = answer_body(outcome);
    let Json::Object(answers) = field(&body, "answers") else {
        panic!("a state keyword answers the System One format");
    };
    assert_eq!(answers.keys().collect::<Vec<_>>(), ["first"]);
    assert_eq!(mock.finish().unwrap().line, "POST /v1/decisions HTTP/1.1");
}

#[rstest]
#[case::negative_timeout(r#"{"model":"openai/jev-oracle","timeout":-1}"#, "timeout")]
#[case::text_timeout(r#"{"model":"openai/jev-oracle","timeout":"soon"}"#, "timeout")]
#[case::number_api_base(r#"{"model":"openai/jev-oracle","api_base":7}"#, "api_base")]
#[case::list_headers(
    r#"{"model":"openai/jev-oracle","extra_headers":["x"]}"#,
    "extra_headers"
)]
#[case::missing_model(r#"{"input":"The sky is blue."}"#, "model")]
#[case::null_model(r#"{"model":null}"#, "model")]
#[tokio::test]
async fn decisions_executor_names_the_argument_it_cannot_read(
    #[case] args: &str,
    #[case] key: &str,
) {
    let answer = executor(DecisionCall::SystemOne)
        .call(request("asystemone", args))
        .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("the {key} argument was read");
    };
    let FailureCause::Argument { key: named, .. } = &failure.cause else {
        panic!("the failure names no argument");
    };
    assert_eq!(named, key);
}
