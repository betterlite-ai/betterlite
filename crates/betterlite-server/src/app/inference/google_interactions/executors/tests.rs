#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};

use super::{FailureExit, interaction_executors};
use crate::app::inference::router_calls::CallExecutors;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const RESULT: &str = r#"{"id":"job-1","model":"provider","status":"completed","steps":[]}"#;

fn upstream(status: &str, body: &str) -> Serving {
    let fields = [("content-type", "application/json")];
    serve(reply(status, &fields, body), Duration::ZERO).unwrap()
}

fn state(base: &Serving) -> Arc<ServerState> {
    let lookup = BTreeMap::from([
        ("GEMINI_API_KEY".to_owned(), "sk-direct".to_owned()),
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", base.address),
        ),
    ]);
    state_for(&ConfigLoader { lookup }.load("").unwrap())
}

fn registered(base: &Serving) -> CallExecutors {
    let mut executors = Vec::new();
    let server = state(base);
    let exit = FailureExit::for_server(&server).unwrap();
    interaction_executors(&server, &mut executors, &Arc::new(exit)).unwrap();
    executors
}

fn request(call_type: &str, args: &str) -> GenericRequest {
    GenericRequest {
        call_type: call_type.to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    }
}

#[tokio::test]
async fn the_four_interaction_call_types_are_registered() {
    let mock = upstream("200 OK", RESULT);
    let executors = registered(&mock);
    let names: Vec<&str> = executors.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "acreate_interaction",
            "aget_interaction",
            "adelete_interaction",
            "acancel_interaction"
        ]
    );
}

#[tokio::test]
async fn a_get_call_answers_its_body_with_the_hidden_params_lifted() {
    let mock = upstream("200 OK", RESULT);
    let executors = registered(&mock);
    let (_, executor) = &executors[1];
    let args =
        r#"{"interaction_id":"job-1","custom_llm_provider":"gemini","litellm_call_id":"get-id"}"#;
    let outcome = executor
        .call(request("aget_interaction", args))
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(answer)) = outcome else {
        panic!("a get call answers JSON");
    };
    assert_eq!(answer.get("id"), Some(&Json::Text("job-1".to_owned())));
    let Some(Json::Object(hidden)) = answer.get("_hidden_params") else {
        panic!("the answer carries its hidden params");
    };
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("get-id".to_owned()))
    );
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "GET /v1beta/interactions/job-1 HTTP/1.1");
}

#[tokio::test]
async fn a_provider_failure_keeps_its_status() {
    let mock = upstream(
        "404 Not Found",
        r#"{"error":{"message":"gone","status":"NOT_FOUND"}}"#,
    );
    let executors = registered(&mock);
    let (_, executor) = &executors[2];
    let args = r#"{"interaction_id":"job-1","custom_llm_provider":"gemini"}"#;
    let Err(error) = executor.call(request("adelete_interaction", args)).await else {
        panic!("a 404 is the call's failure");
    };
    assert_eq!(error.class().metadata().status_code, 404);
    mock.finish().unwrap();
}

#[tokio::test]
async fn an_invalid_argument_is_a_400_before_any_request() {
    let mock = upstream("200 OK", RESULT);
    let executors = registered(&mock);
    let (_, executor) = &executors[1];
    let args = r#"{"interaction_id":"job-1","custom_llm_provider":"gemini","timeout":-1}"#;
    let Err(error) = executor.call(request("aget_interaction", args)).await else {
        panic!("a negative timeout is refused");
    };
    assert_eq!(error.class().metadata().status_code, 400);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_provider_429_keeps_its_retry_after_header_on_the_routed_error() {
    let fields = [("content-type", "application/json"), ("retry-after", "7")];
    let body = r#"{"error":{"message":"slow down","status":"RESOURCE_EXHAUSTED"}}"#;
    let mock = serve(
        reply("429 Too Many Requests", &fields, body),
        Duration::ZERO,
    )
    .unwrap();
    let executors = registered(&mock);
    let (_, executor) = &executors[2];
    let args = r#"{"interaction_id":"job-1","custom_llm_provider":"gemini"}"#;
    let Err(error) = executor.call(request("adelete_interaction", args)).await else {
        panic!("a 429 is the call's failure");
    };
    assert_eq!(error.class().metadata().status_code, 429);
    let GenericError::Failed(failure) = error else {
        panic!("a provider failure is a failed call");
    };
    let headers = failure.response_headers.unwrap();
    assert_eq!(headers.get("retry-after"), Some("7"));
    mock.finish().unwrap();
}
