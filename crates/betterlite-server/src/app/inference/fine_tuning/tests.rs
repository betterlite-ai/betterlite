#![cfg(test)]

mod mount_routes;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::ports::IdSource;
use rstest::rstest;

use super::resolved::{RouterTuning, executor};
use crate::api::fine_tuning_cancel::ports::{CancelError, ResolvedModelExecutor as _};
use crate::api::fine_tuning_routes::ports::{ResolvedModelExecutor as _, TuningError};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::state::ServerState;

const JOB: &str = r#"{"id":"ftjob-1","object":"fine_tuning.job","created_at":1720000000,"model":"gpt-4o-mini","status":"queued","training_file":"file-train","organization_id":"org-a","result_files":[],"seed":3,"hyperparameters":{"n_epochs":3}}"#;
const PAGE: &str = r#"{"object":"list","data":[{"id":"ftjob-2","object":"fine_tuning.job","created_at":1720000100,"model":"gpt-4o-mini","status":"running","training_file":"file-train","organization_id":"org-a","result_files":[],"seed":4,"hyperparameters":{"n_epochs":2}}],"has_more":false}"#;
const SERVER_ERROR: &str =
    r#"{"error":{"message":"upstream broke","type":"server_error","param":null,"code":null}}"#;
const NOT_FOUND: &str = r#"{"error":{"message":"job ftjob-1 not found","type":"invalid_request_error","param":null,"code":null}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
// a managed file id: litellm_proxy:application/octet-stream;unified_id,4c1d2e;target_model_names,ft-group
const UNIFIED_FILE: &str = "bGl0ZWxsbV9wcm94eTphcHBsaWNhdGlvbi9vY3RldC1zdHJlYW07dW5pZmllZF9pZCw0YzFkMmU7dGFyZ2V0X21vZGVsX25hbWVzLGZ0LWdyb3Vw";
const RETRY_ENVIRONMENT: [(&str, &str); 3] = [
    ("INITIAL_RETRY_DELAY", "0"),
    ("MAX_RETRY_DELAY", "0"),
    ("JITTER", "0"),
];
const NO_EXECUTOR: &str = "no executor is registered";
const ROUTER_MISSING: &str = "LLM Router not initialized";

// the four ports, one per fine-tuning call type the router serves
#[derive(Clone, Copy)]
enum Port {
    Create,
    Retrieve,
    List,
    Cancel,
}

// ft-group's two deployments at the given upstreams, keyed sk-a and sk-b, with one retry
fn group_config(first: SocketAddr, second: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: ft-group\n    model_info:\n      id: ft-a\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{first}/v1\n      api_key: sk-a\n  - model_name: ft-group\n    model_info:\n      id: ft-b\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{second}/v1\n      api_key: sk-b\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 1\n"
    )
}

fn installed(source: &str) -> Arc<ServerState> {
    let environment =
        BTreeMap::from(RETRY_ENVIRONMENT.map(|(name, value)| (name.to_owned(), value.to_owned())));
    let state = state_from(source, &environment);
    assert!(install_router(&state, false));
    state
}

fn data(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn bearer(request: &Request) -> &'static str {
    let head = request.head.to_ascii_lowercase();
    if head.contains("authorization: bearer sk-a") {
        return "sk-a";
    }
    assert!(head.contains("authorization: bearer sk-b"), "{head}");
    "sk-b"
}

fn hidden_text<'map>(hidden: &'map JsonMap, key: &str) -> Option<&'map str> {
    hidden.get(key).and_then(JsonValue::as_str)
}

struct FixedCallId;

impl IdSource for FixedCallId {
    fn next_call_id(&self) -> String {
        String::from("fixed-call-id")
    }
}

fn failure(error: TuningError) -> (&'static str, String, Option<u16>) {
    let TuningError::Raised {
        class,
        message,
        status,
    } = error
    else {
        panic!("the port answered a route error instead of the router's raise");
    };
    (class, message, status)
}

#[tokio::test]
async fn router_create_with_a_unified_file_reaches_a_deployment_with_its_key() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let address = upstream.address;
    let tuning = executor(&installed(&group_config(address, address))).unwrap();
    let body = format!(r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}"}}"#);
    let Ok(Some(job)) = tuning.create(&data(&body), UNIFIED_FILE).await else {
        panic!("the routed create failed");
    };
    let request = upstream.finish().unwrap();
    assert_eq!(request.line, "POST /v1/fine_tuning/jobs HTTP/1.1");
    assert!(request.body.contains(UNIFIED_FILE), "{}", request.body);
    let expected_id = if bearer(&request) == "sk-a" {
        "ft-a"
    } else {
        "ft-b"
    };
    assert_eq!(job.job.id, "ftjob-1");
    assert_eq!(hidden_text(&job.hidden, "model_id"), Some(expected_id));
    let api_base = format!("http://{address}/v1");
    assert_eq!(
        hidden_text(&job.hidden, "api_base"),
        Some(api_base.as_str())
    );
}

#[tokio::test]
async fn router_create_retries_a_500_on_the_other_deployment() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &JSON_HEADERS, SERVER_ERROR),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let address = upstream.address;
    // Retryable statuses do not skip a deployment. Cool it on the first failure so the retry has one choice.
    let config = format!("{}  allowed_fails: 0\n", group_config(address, address));
    let state = installed(&config);
    let tuning = executor(&state).unwrap();
    let body = format!(r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}"}}"#);
    let Ok(Some(job)) = tuning.create(&data(&body), UNIFIED_FILE).await else {
        panic!("the retried create failed");
    };
    assert_eq!(job.job.id, "ftjob-1");
    let requests = upstream.finish().unwrap();
    let [failed, retried] = requests.as_slice() else {
        panic!("the upstream saw {} requests", requests.len());
    };
    assert_eq!(retried.line, "POST /v1/fine_tuning/jobs HTTP/1.1");
    assert_ne!(bearer(failed), bearer(retried));
    let failed_id = if bearer(failed) == "sk-a" {
        "ft-a"
    } else {
        "ft-b"
    };
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute(failed_id), 1);
    let group = ["ft-a".to_owned(), "ft-b".to_owned()];
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&group).unwrap(),
        vec![failed_id.to_owned()]
    );
}

#[tokio::test]
async fn router_create_stamps_the_injected_call_id() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let address = upstream.address;
    let state = installed(&group_config(address, address));
    let tuning = RouterTuning {
        calls: Arc::new(router_calls(&state).unwrap()),
        redactor: Arc::clone(&state.redactor),
        ids: Arc::new(FixedCallId),
    };
    let body = format!(r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}"}}"#);
    let Ok(Some(job)) = tuning.create(&data(&body), UNIFIED_FILE).await else {
        panic!("the routed create failed");
    };
    assert_eq!(
        hidden_text(&job.hidden, "litellm_call_id"),
        Some("fixed-call-id")
    );
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/fine_tuning/jobs HTTP/1.1"
    );
}

#[tokio::test]
async fn router_create_keeps_a_supplied_call_id() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let address = upstream.address;
    let state = installed(&group_config(address, address));
    let tuning = RouterTuning {
        calls: Arc::new(router_calls(&state).unwrap()),
        redactor: Arc::clone(&state.redactor),
        ids: Arc::new(FixedCallId),
    };
    let body = format!(
        r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}","litellm_call_id":"given-id"}}"#
    );
    let Ok(Some(job)) = tuning.create(&data(&body), UNIFIED_FILE).await else {
        panic!("the routed create failed");
    };
    assert_eq!(
        hidden_text(&job.hidden, "litellm_call_id"),
        Some("given-id")
    );
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/fine_tuning/jobs HTTP/1.1"
    );
}

#[tokio::test]
async fn router_list_sends_after_and_limit_and_answers_the_page() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, PAGE), Duration::ZERO).unwrap();
    let tuning = executor(&installed(&group_config(
        upstream.address,
        upstream.address,
    )))
    .unwrap();
    let Ok(Some(page)) = tuning
        .list(&data(r#"{"model":"ft-group"}"#), Some("ft_prev"), Some(7))
        .await
    else {
        panic!("the routed list failed");
    };
    let request = upstream.finish().unwrap();
    assert_eq!(
        request.line,
        "GET /v1/fine_tuning/jobs?after=ft_prev&limit=7 HTTP/1.1"
    );
    assert_eq!(page.get("has_more"), Some(&JsonValue::Bool(false)));
    assert!(!page.contains_key("_hidden_params"));
    let listed = page.get("data").and_then(JsonValue::as_array).unwrap();
    assert_eq!(listed.len(), 1);
}

#[tokio::test]
async fn router_retrieve_and_cancel_with_a_unified_job_id_reach_the_job() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_HEADERS, JOB),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let tuning = executor(&installed(&group_config(
        upstream.address,
        upstream.address,
    )))
    .unwrap();
    let fields = data(r#"{"model":"ft-group","fine_tuning_job_id":"ftjob-1"}"#);
    let Ok(Some(retrieved)) = tuning.retrieve(&fields, "ftjob-1").await else {
        panic!("the routed retrieve failed");
    };
    assert!(hidden_text(&retrieved.hidden, "model_id").is_some());
    let Ok(Some(cancelled)) = tuning.cancel(&fields, "ftjob-1").await else {
        panic!("the routed cancel failed");
    };
    assert_eq!([retrieved.job.id, cancelled.job.id], ["ftjob-1", "ftjob-1"]);
    let lines: Vec<String> = upstream
        .finish()
        .unwrap()
        .into_iter()
        .map(|request| request.line)
        .collect();
    assert_eq!(
        lines,
        [
            "GET /v1/fine_tuning/jobs/ftjob-1 HTTP/1.1",
            "POST /v1/fine_tuning/jobs/ftjob-1/cancel HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn router_provider_404_keeps_its_status_through_the_port() {
    // a second answer serves the retry, should the router try the other deployment
    let upstream = serve_each(vec![
        reply("404 Not Found", &JSON_HEADERS, NOT_FOUND),
        reply("404 Not Found", &JSON_HEADERS, NOT_FOUND),
    ])
    .unwrap();
    let tuning = executor(&installed(&group_config(
        upstream.address,
        upstream.address,
    )))
    .unwrap();
    let fields = data(r#"{"model":"ft-group","fine_tuning_job_id":"ftjob-1"}"#);
    let Err(error) = tuning.retrieve(&fields, "ftjob-1").await else {
        panic!("the provider 404 answered a job");
    };
    let (class, message, status) = failure(error);
    assert_eq!(status, Some(404));
    assert_eq!(class, "NotFoundError");
    assert!(message.contains("job ftjob-1 not found"), "{message}");
}

// the message a port answers for a group the router holds no deployment of
async fn missing_group_message(tuning: &RouterTuning, call: Port) -> String {
    let fields = data(
        r#"{"model":"missing-group","fine_tuning_job_id":"ftjob-1","training_file":"file-train"}"#,
    );
    let refused = match call {
        Port::Create => tuning.create(&fields, "file-train").await.err(),
        Port::Retrieve => tuning.retrieve(&fields, "ftjob-1").await.err(),
        Port::List => tuning.list(&fields, None, None).await.err(),
        Port::Cancel => {
            let Err(CancelError::Raised { message, .. }) = tuning.cancel(&fields, "ftjob-1").await
            else {
                panic!("a cancel for a missing group answered a job");
            };
            return message;
        }
    };
    let Some(error) = refused else {
        panic!("a call for a missing group answered");
    };
    failure(error).1
}

#[rstest]
#[case::create(Port::Create)]
#[case::retrieve(Port::Retrieve)]
#[case::list(Port::List)]
#[case::cancel(Port::Cancel)]
#[tokio::test]
async fn router_calls_answer_every_fine_tuning_call_type(#[case] call: Port) {
    let unused: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let tuning = executor(&installed(&group_config(unused, unused))).unwrap();
    let message = missing_group_message(&tuning, call).await;
    assert!(!message.contains(NO_EXECUTOR), "{message}");
    assert!(message.contains("missing-group"), "{message}");
}

#[tokio::test]
async fn router_with_an_empty_model_list_answers_the_no_deployment_error() {
    let Some(tuning) = executor(&installed(
        "model_list: []\nrouter_settings:\n  num_retries: 0\n",
    )) else {
        panic!("a config with an empty model_list got no router executor");
    };
    let fields = data(r#"{"model":"ft-group","training_file":"file-train"}"#);
    let Err(error) = tuning.create(&fields, "file-train").await else {
        panic!("a create on an empty router answered a job");
    };
    let (_class, message, _status) = failure(error);
    assert!(!message.contains(ROUTER_MISSING), "{message}");
    assert!(message.contains("ft-group"), "{message}");
}
