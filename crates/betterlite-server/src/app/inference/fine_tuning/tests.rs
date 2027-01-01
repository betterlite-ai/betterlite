#![cfg(test)]

mod mount_routes;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::retry_policy::RetryFamily;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::fine_tuning_dispatch::error::{
    FineTuningDispatchError, ResponseOrigin,
};
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;
use betterlite_sdk::call_wrapper::ports::IdSource;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use rstest::rstest;

use super::executors::executors;
use super::executors::failure::ServiceFailure;
use super::raised::Raised;
use super::resolved::{RouterTuning, executor, split_outcome};
use crate::api::batch_create_route::answer::split_answer;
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
const CREATE: &str = "POST /v1/fine_tuning/jobs HTTP/1.1";
const FILE_ID: &str =
    "litellm_proxy:application/octet-stream;unified_id,4c1d2e;target_model_names,ft-group";
const JOB_ID: &str = "litellm_proxy:fine_tuning.job;unified_id,ftjob-1;target_model_names,ft-group";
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
        "model_list:\n  - model_name: ft-group\n    model_info:\n      id: ft-a\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{first}/v1\n      api_key: sk-a\n      weight: 1\n  - model_name: ft-group\n    model_info:\n      id: ft-b\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{second}/v1\n      api_key: sk-b\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 1\n"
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

fn create_data() -> JsonMap {
    data(&format!(
        r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}"}}"#
    ))
}

// Weight fixes the first pick, and the zero-weight deployment remains available when the first cools down.
fn pair(body: &str) -> (Arc<ServerState>, Serving, Serving) {
    let first = serve(reply("200 OK", &JSON_HEADERS, body), Duration::ZERO).unwrap();
    let second = serve(reply("200 OK", &JSON_HEADERS, body), Duration::ZERO).unwrap();
    let state = installed(&group_config(first.address, second.address));
    (state, first, second)
}

fn assert_key(request: &Request, key: &str) {
    let expected = format!("authorization: Bearer {key}");
    let mut lines = request.head.lines();
    assert!(lines.any(|line| line.eq_ignore_ascii_case(&expected)));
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
    let (state, first, second) = pair(JOB);
    let tuning = executor(&state).unwrap();
    let Ok(Some(job)) = tuning.create(&create_data(), FILE_ID).await else {
        panic!("the routed create failed");
    };
    let api_base = format!("http://{}/v1", first.address);
    let request = first.finish().unwrap();
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(request.line, CREATE);
    assert_key(&request, "sk-a");
    let sent = data(&request.body);
    assert_eq!(hidden_text(&sent, "training_file"), Some(UNIFIED_FILE));
    assert_eq!(hidden_text(&sent, "model"), Some("openai/gpt-4o-mini"));
    assert_eq!(job.job.id, "ftjob-1");
    assert_eq!(job.job.training_file, "file-train");
    assert_eq!(hidden_text(&job.hidden, "model_id"), Some("ft-a"));
    assert_eq!(
        hidden_text(&job.hidden, "api_base"),
        Some(api_base.as_str())
    );
}

#[tokio::test]
async fn router_create_retries_a_500_on_the_other_deployment() {
    let first = serve(
        reply("500 Internal Server Error", &JSON_HEADERS, SERVER_ERROR),
        Duration::ZERO,
    )
    .unwrap();
    let second = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let config = format!(
        "{}  allowed_fails: 0\n",
        group_config(first.address, second.address)
    );
    let state = installed(&config);
    let tuning = executor(&state).unwrap();
    let Ok(Some(job)) = tuning.create(&create_data(), FILE_ID).await else {
        panic!("the retried create failed");
    };
    assert_eq!(job.job.id, "ftjob-1");
    assert_eq!(hidden_text(&job.hidden, "model_id"), Some("ft-b"));
    let api_base = format!("http://{}/v1", second.address);
    assert_eq!(
        hidden_text(&job.hidden, "api_base"),
        Some(api_base.as_str())
    );
    let failed = first.finish().unwrap();
    let retried = second.finish().unwrap();
    assert_eq!(failed.line, CREATE);
    assert_eq!(retried.line, failed.line);
    assert_eq!(data(&retried.body), data(&failed.body));
    assert_key(&failed, "sk-a");
    assert_key(&retried, "sk-b");
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("ft-a"), 1);
    let group = ["ft-a".to_owned(), "ft-b".to_owned()];
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&group).unwrap(),
        vec!["ft-a".to_owned()]
    );
}

#[tokio::test]
async fn router_create_prefers_the_caller_key_and_the_deployment_provider() {
    let (state, first, second) = pair(JOB);
    let tuning = executor(&state).unwrap();
    let fields = data(&format!(
        r#"{{"model":"ft-group","training_file":"{UNIFIED_FILE}","custom_llm_provider":"azure","api_key":"sk-caller","integrations":["wandb"]}}"#
    ));
    let Ok(Some(job)) = tuning.create(&fields, FILE_ID).await else {
        panic!("the deployment supplies its OpenAI provider");
    };
    let request = first.finish().unwrap();
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(request.line, CREATE);
    assert_key(&request, "sk-caller");
    let sent = data(&request.body);
    assert_eq!(sent.get("integrations"), fields.get("integrations"));
    assert!(!sent.contains_key("api_key"));
    assert_eq!(
        hidden_text(&job.hidden, "litellm_model_name"),
        Some("openai/gpt-4o-mini")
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
    let (state, first, second) = pair(PAGE);
    let tuning = executor(&state).unwrap();
    let Ok(Some(page)) = tuning
        .list(&data(r#"{"model":"ft-group"}"#), Some("ft_prev"), Some(7))
        .await
    else {
        panic!("the routed list failed");
    };
    let request = first.finish().unwrap();
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
    assert_key(&request, "sk-a");
    assert_eq!(
        request.line,
        "GET /v1/fine_tuning/jobs?after=ft_prev&limit=7 HTTP/1.1"
    );
    assert_eq!(page.get("has_more"), Some(&JsonValue::Bool(false)));
    assert!(!page.contains_key("_hidden_params"));
    let listed = page.get("data").and_then(JsonValue::as_array).unwrap();
    let [JsonValue::Object(item)] = listed.as_slice() else {
        panic!("expected a page with one job");
    };
    assert_eq!(hidden_text(item, "id"), Some("ftjob-2"));
}

#[tokio::test]
async fn router_list_without_paging_keeps_metadata_on_the_generic_outcome() {
    let (state, first, second) = pair(PAGE);
    let calls = router_calls(&state).unwrap();
    let request = GenericRequest {
        call_type: "alist_fine_tuning_jobs".to_owned(),
        args: serde_json::from_str(r#"{"model":"ft-group","litellm_call_id":"list-id"}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Json(answer) = calls.generic.generic_call(request).await.unwrap() else {
        panic!("a routed list should return JSON");
    };
    let (page, hidden) = split_answer::<JsonMap>(&answer).unwrap();
    assert_eq!(hidden_text(&page, "object"), Some("list"));
    assert_eq!(hidden_text(&hidden, "model_id"), Some("ft-a"));
    let base = format!("http://{}/v1", first.address);
    assert_eq!(hidden_text(&hidden, "api_base"), Some(base.as_str()));
    assert_eq!(hidden_text(&hidden, "litellm_call_id"), Some("list-id"));
    assert!(hidden.contains_key("_response_ms"));
    assert_eq!(
        first.finish().unwrap().line,
        "GET /v1/fine_tuning/jobs HTTP/1.1"
    );
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn router_list_keeps_a_zero_limit_without_a_cursor() {
    let (state, first, second) = pair(PAGE);
    let tuning = executor(&state).unwrap();
    let result = tuning
        .list(&data(r#"{"model":"ft-group"}"#), None, Some(0))
        .await;
    assert!(matches!(result, Ok(Some(_))));
    assert_eq!(
        first.finish().unwrap().line,
        "GET /v1/fine_tuning/jobs?limit=0 HTTP/1.1"
    );
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn router_retrieve_and_cancel_with_a_unified_job_id_reach_the_job() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_HEADERS, JOB),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let backup = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let state = installed(&group_config(upstream.address, backup.address));
    let tuning = executor(&state).unwrap();
    let encoded = STANDARD.encode(JOB_ID);
    let fields = data(&format!(
        r#"{{"model":"ft-group","fine_tuning_job_id":"{encoded}"}}"#
    ));
    let Ok(Some(retrieved)) = tuning.retrieve(&fields, JOB_ID).await else {
        panic!("the routed retrieve failed");
    };
    let Ok(Some(cancelled)) = tuning.cancel(&fields, JOB_ID).await else {
        panic!("the routed cancel failed");
    };
    assert_eq!([retrieved.job.id, cancelled.job.id], ["ftjob-1", "ftjob-1"]);
    assert_eq!(hidden_text(&retrieved.hidden, "model_id"), Some("ft-a"));
    assert_eq!(hidden_text(&cancelled.hidden, "model_id"), Some("ft-a"));
    let requests = upstream.finish().unwrap();
    assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
    let [get, post] = requests.as_slice() else {
        panic!("expected one retrieve and one cancel");
    };
    assert_key(get, "sk-a");
    assert_key(post, "sk-a");
    let segment = encoded.replace('=', "%3D");
    assert_eq!(
        get.line,
        format!("GET /v1/fine_tuning/jobs/{segment} HTTP/1.1")
    );
    assert_eq!(
        post.line,
        format!("POST /v1/fine_tuning/jobs/{segment}/cancel HTTP/1.1")
    );
}

#[tokio::test]
async fn router_cancel_keeps_the_provider_conflict_status() {
    let body = r#"{"error":{"message":"job already cancelled"}}"#;
    let upstream = serve(reply("409 Conflict", &JSON_HEADERS, body), Duration::ZERO).unwrap();
    let tuning = executor(&installed(&group_config(
        upstream.address,
        upstream.address,
    )))
    .unwrap();
    let fields = data(r#"{"model":"ft-group","fine_tuning_job_id":"ftjob-1","num_retries":0}"#);
    let Err(CancelError::Raised {
        status, message, ..
    }) = tuning.cancel(&fields, "ftjob-1").await
    else {
        panic!("the port should report the failed cancel");
    };
    assert_eq!(status, Some(409));
    assert!(message.contains("job already cancelled"), "{message}");
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/fine_tuning/jobs/ftjob-1/cancel HTTP/1.1"
    );
}

#[tokio::test]
async fn router_provider_404_keeps_its_status_through_the_port() {
    let upstream = serve(
        reply("404 Not Found", &JSON_HEADERS, NOT_FOUND),
        Duration::ZERO,
    )
    .unwrap();
    let tuning = executor(&installed(&group_config(
        upstream.address,
        upstream.address,
    )))
    .unwrap();
    let fields = data(r#"{"model":"ft-group","fine_tuning_job_id":"ftjob-1","num_retries":0}"#);
    let Err(error) = tuning.retrieve(&fields, "ftjob-1").await else {
        panic!("the provider 404 answered a job");
    };
    let (class, message, status) = failure(error);
    assert_eq!(status, Some(404));
    assert_eq!(class, "NotFoundError");
    assert!(message.contains("job ftjob-1 not found"), "{message}");
    assert_eq!(
        upstream.finish().unwrap().line,
        "GET /v1/fine_tuning/jobs/ftjob-1 HTTP/1.1"
    );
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

#[rstest]
#[case::bytes(&GenericOutcome::Bytes(Vec::new()), "acreate_fine_tuning_job")]
#[case::hidden(&GenericOutcome::Json(serde_json::from_str(r#"{"_hidden_params":7}"#).unwrap()), "the response fields are invalid")]
fn router_invalid_outcomes_raise_conversion_errors(
    #[case] outcome: &GenericOutcome,
    #[case] reason: &str,
) {
    let result = split_outcome("acreate_fine_tuning_job", outcome);
    let Err(error) = result else {
        panic!("the port accepted an invalid response");
    };
    let (class, message, status) = failure(TuningError::from(error));
    assert_eq!(class, "Exception");
    assert!(message.contains(reason), "{message}");
    assert_eq!(status, None);
}

async fn list_failure(state: &Arc<ServerState>, args: &str) -> GenericError {
    let name = "alist_fine_tuning_jobs";
    let (_, list) = executors(state)
        .unwrap()
        .into_iter()
        .find(|(kind, _)| kind == name)
        .unwrap();
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let Err(error) = list.call(request).await else {
        panic!("the list executor answered an unexpected page");
    };
    error
}

#[tokio::test]
async fn router_list_preserves_provider_headers_for_retry() {
    let body = r#"{"error":{"message":"slow down"}}"#;
    let upstream = serve(
        reply("429 Too Many Requests", &[("retry-after", "5")], body),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(&group_config(upstream.address, upstream.address));
    let args = format!(
        r#"{{"model":"openai/gpt-4o-mini","custom_llm_provider":"openai","api_base":"http://{}/v1","api_key":"sk-a","limit":null,"after":null}}"#,
        upstream.address
    );
    let GenericError::Failed(error) = list_failure(&state, &args).await else {
        panic!("the registered list executor should report a provider error");
    };
    assert_eq!(
        error.response_headers.unwrap().get("retry-after"),
        Some("5")
    );
    assert_eq!(
        upstream.finish().unwrap().line,
        "GET /v1/fine_tuning/jobs HTTP/1.1"
    );
}

#[rstest]
#[case::bad_request("400 Bad Request", 400, "BadRequestError")]
#[case::unprocessable("422 Unprocessable Entity", 422, "UnprocessableEntityError")]
#[tokio::test]
async fn router_sdk_rejections_skip_bad_request_retries(
    #[case] line: &str,
    #[case] expected: u16,
    #[case] name: &str,
) {
    let param = if expected == 400 { r#""None""# } else { "null" };
    let body = format!(r#"{{"error":{{"message":"invalid dataset","param":{param}}}}}"#);
    let first = serve(reply(line, &JSON_HEADERS, &body), Duration::ZERO).unwrap();
    let second = serve(reply("200 OK", &JSON_HEADERS, JOB), Duration::ZERO).unwrap();
    let config = format!(
        "{}  retry_policy:\n    BadRequestErrorRetries: 1\n",
        group_config(first.address, second.address)
    );
    let tuning = executor(&installed(&config)).unwrap();
    let Err(error) = tuning.create(&create_data(), FILE_ID).await else {
        panic!("a rejected dataset must not be retried");
    };
    let (class, message, status) = failure(error);
    assert_eq!(class, name);
    assert_eq!(status, Some(expected));
    assert!(message.contains("invalid dataset"), "{message}");
    assert_eq!(first.finish().unwrap().line, CREATE);
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::bad_request("400 Bad Request", "400")]
#[case::unprocessable("422 Unprocessable Entity", "422")]
#[tokio::test]
async fn router_rejection_keeps_the_training_file_param(#[case] status: &str, #[case] code: &str) {
    let body = r#"{"error":{"message":"bad file","type":"invalid_request_error","param":"training_file","code":"invalid_file"}}"#;
    let upstream = serve(reply(status, &JSON_HEADERS, body), Duration::ZERO).unwrap();
    let state = installed(&group_config(upstream.address, upstream.address));
    let tuning = executor(&state).unwrap();
    let Err(TuningError::Proxy(error)) = tuning.create(&create_data(), FILE_ID).await else {
        panic!("the provider rejection must reach the proxy");
    };
    let answer = error.to_body();
    assert_eq!(answer.param.as_deref(), Some("training_file"));
    assert_eq!(answer.code, code);
    assert!(answer.message.contains("bad file"));
    assert_eq!(upstream.finish().unwrap().line, CREATE);
}

#[rstest]
#[case::redirect(300, ResponseOrigin::Vertex, "vertex_ai", "APIError")]
#[case::bad_request(400, ResponseOrigin::Vertex, "vertex_ai", "APIError")]
#[case::unavailable(503, ResponseOrigin::Vertex, "vertex_ai", "APIError")]
#[case::unauthorized(401, ResponseOrigin::Sdk, "openai", "AuthenticationError")]
#[case::forbidden(403, ResponseOrigin::Sdk, "openai", "PermissionDeniedError")]
#[case::vertex_forbidden(403, ResponseOrigin::Vertex, "vertex_ai", "APIError")]
#[case::sdk(400, ResponseOrigin::Sdk, "openai", "BadRequestError")]
#[case::azure(422, ResponseOrigin::Sdk, "azure", "UnprocessableEntityError")]
fn router_provider_errors_have_no_retry_family(
    #[case] status: u16,
    #[case] origin: ResponseOrigin,
    #[case] provider: &str,
    #[case] name: &str,
) {
    let dispatch = FineTuningDispatchError::Provider {
        origin,
        wire: Box::default(),
        status,
        body: serde_json::from_str(r#"{"param":"ignored","error":{"message":"rejected"}}"#)
            .unwrap(),
        headers: BTreeMap::new(),
    };
    let tuning = TuningFailure::Create(FineTuningCreateError::Dispatch(dispatch));
    let error = ServiceFailure::Tuning(tuning).generic(provider);
    assert_eq!(RetryFamily::from(&error.class()), RetryFamily::None);
    assert_eq!(
        matches!(error.class(), ErrorClass::PermissionDenied(_)),
        matches!((origin, status), (ResponseOrigin::Sdk, 401 | 403))
    );
    let (class, message, code) = failure(TuningError::from(Raised::from(error)));
    assert_eq!(class, name);
    assert_eq!(code, Some(status));
    assert!(message.contains("rejected"));
}

#[rstest]
#[case::cursor(r#"{"after":42}"#, "after")]
#[case::limit(r#"{"limit":"7"}"#, "limit")]
#[case::fraction(r#"{"limit":0.5}"#, "limit")]
#[case::timeout(r#"{"custom_llm_provider":"openai","timeout":"invalid"}"#, "timeout")]
#[case::url(
    r#"{"custom_llm_provider":"openai","api_base":"bad-url","api_key":"sk-a"}"#,
    "URL"
)]
#[tokio::test]
async fn router_local_errors_have_no_provider_response(#[case] args: &str, #[case] reason: &str) {
    let state = installed("model_list: []\n");
    let error = list_failure(&state, args).await;
    let (class, message, status) = failure(TuningError::from(Raised::from(error)));
    assert_eq!(class, "Exception");
    assert_eq!(status, None);
    assert!(message.contains(reason), "{message}");
}

#[test]
fn router_job_decode_error_keeps_the_json_message() {
    let invalid = serde_json::from_str::<JsonMap>("false").unwrap_err();
    let expected = invalid.to_string();
    let raised = Raised::from(invalid);
    let (class, message, status) = failure(TuningError::from(raised));
    assert_eq!(class, "Exception");
    assert_eq!(message, expected);
    assert_eq!(status, None);
}

#[test]
fn router_unsupported_provider_keeps_the_litellm_retry_family() {
    let source = FineTuningCreateError::Unsupported {
        provider: "bedrock".to_owned(),
    };
    let error = ServiceFailure::Tuning(TuningFailure::Create(source)).generic("bedrock");
    assert_eq!(RetryFamily::from(&error.class()), RetryFamily::BadRequest);
}

#[rstest]
#[case::unauthorized("401 Unauthorized", 401, "AuthenticationError")]
#[case::forbidden("403 Forbidden", 403, "PermissionDeniedError")]
#[tokio::test]
async fn router_single_deployment_stops_on_sdk_auth_failure(
    #[case] line: &str,
    #[case] status: u16,
    #[case] name: &str,
) {
    let upstream = serve_each(vec![
        reply(line, &JSON_HEADERS, r#"{"error":{"message":"denied"}}"#),
        reply("200 OK", &JSON_HEADERS, JOB),
    ])
    .unwrap();
    let config = format!(
        "model_list:\n  - model_name: ft-group\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: sk-a\nrouter_settings:\n  num_retries: 1\n  disable_cooldowns: true\n",
        upstream.address
    );
    let tuning = executor(&installed(&config)).unwrap();
    let Err(error) = tuning.create(&create_data(), FILE_ID).await else {
        panic!("authentication failure was retried");
    };
    let (class, message, code) = failure(error);
    assert_eq!((class, code), (name, Some(status)));
    assert!(message.contains("denied"));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}
