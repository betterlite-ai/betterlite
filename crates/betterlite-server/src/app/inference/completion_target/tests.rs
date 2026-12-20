#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::{Request as ProviderRequest, read_request};
use betterlite_http_fixture::server::{READ_TIMEOUT, Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, class_name, class_status};
use betterlite_sdk::call_wrapper::target::CallTarget;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::runtime::Builder;

use super::targets::{SdkAsyncTarget, SdkBlockingTarget};
use super::{Client, CompletionError};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CONFIG: &str = "general_settings:\n  master_key: oracle-master\n  disable_budget_reservation: true\nmodel_list:\n  - model_name: gpt-4o-mini\n    model_info:\n      id: gpt-4o-mini\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      mock_response: configured\n";
const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o-mini","created":1,"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
const FAILURE: &str = r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;

fn client(base: String) -> Arc<Client> {
    let environment = BTreeMap::from([
        (String::from("OPENAI_BASE_URL"), base),
        (String::from("OPENAI_API_KEY"), String::from("fixture-key")),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(CONFIG)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(memory));
    Arc::new(Client::from_server(&state).unwrap())
}

fn answer_bytes() -> Vec<u8> {
    reply("200 OK", &[("content-type", "application/json")], ANSWER)
}

fn failure_bytes() -> Vec<u8> {
    reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        FAILURE,
    )
}

fn answer() -> Serving {
    serve(answer_bytes(), Duration::ZERO).unwrap()
}

fn failure() -> Serving {
    serve(failure_bytes(), Duration::ZERO).unwrap()
}

struct SequenceFixture {
    address: SocketAddr,
    worker: thread::JoinHandle<Result<[ProviderRequest; 3], FixtureError>>,
}

fn accept_answer(listener: &TcpListener, response: &[u8]) -> Result<ProviderRequest, FixtureError> {
    let (mut stream, _peer) = listener.accept()?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let request = read_request(&mut stream)?;
    stream.write_all(response)?;
    Ok(request)
}

fn retry_fixture() -> SequenceFixture {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = thread::Builder::new()
        .name("retry-fixture".to_owned())
        .spawn(move || {
            let first = accept_answer(&listener, &failure_bytes())?;
            let second = accept_answer(&listener, &failure_bytes())?;
            let third = accept_answer(&listener, &answer_bytes())?;
            Ok([first, second, third])
        })
        .unwrap();
    SequenceFixture { address, worker }
}

fn request() -> RequestMap {
    serde_json::from_str(
        r#"{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"temperature":0.2,"stream":false}"#,
    )
    .unwrap()
}

fn retry_request() -> RequestMap {
    serde_json::from_str(
        r#"{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"temperature":0.2,"stream":false,"num_retries":2}"#,
    )
    .unwrap()
}

fn unknown_model_request() -> RequestMap {
    serde_json::from_str(r#"{"model":"nope-xyz","messages":[{"role":"user","content":"hi"}]}"#)
        .unwrap()
}

fn completion_text(outcome: CallOutcome) -> String {
    let CallOutcome::Response(body) = outcome else {
        panic!("expected a completion response");
    };
    let completion: ChatResponse =
        serde_json::from_value(serde_json::to_value(body).unwrap()).unwrap();
    let choice = completion.choices.into_iter().next().unwrap();
    choice.message.content.unwrap_or_default()
}

fn assert_sent(sent: &ProviderRequest) {
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    let fields: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["model"], Json::Text(String::from("gpt-4o-mini")));
}

fn assert_sdk_error(error: &CallError) {
    assert_eq!(class_name(&error.class), "InternalServerError");
    assert_eq!(class_status(&error.class), Some(500));
}

fn assert_bad_request(error: &CallError) {
    assert_eq!(class_name(&error.class), "BadRequestError");
    assert_eq!(class_status(&error.class), Some(400));
}

async fn assert_retry(target: &dyn CallTarget, fixture: SequenceFixture) {
    let error = target.call(request(), None).await.unwrap_err();
    assert_sdk_error(&error);
    let outcome = target.retry(retry_request(), None).await.unwrap();
    assert_eq!(completion_text(outcome), "Hello");
    let sent = fixture.worker.join().unwrap().unwrap();
    assert_sent(&sent[0]);
    assert_sent(&sent[1]);
    assert_sent(&sent[2]);
}

#[tokio::test]
async fn async_call_answers_upstream_completion() {
    let upstream = answer();
    let target = SdkAsyncTarget {
        client: client(format!("http://{}/v1", upstream.address)),
    };
    assert_eq!(target.name(), "acompletion");
    let outcome = target.call(request(), None).await.unwrap();
    assert_eq!(completion_text(outcome), "Hello");
    assert_sent(&upstream.finish().unwrap());
}

#[tokio::test]
async fn async_call_answers_sdk_error() {
    let upstream = failure();
    let target = SdkAsyncTarget {
        client: client(format!("http://{}/v1", upstream.address)),
    };
    let error = target.call(request(), None).await.unwrap_err();
    assert_sdk_error(&error);
    assert_sent(&upstream.finish().unwrap());
}

#[tokio::test]
async fn async_retry_answers_after_failure() {
    let fixture = retry_fixture();
    let target = SdkAsyncTarget {
        client: client(format!("http://{}/v1", fixture.address)),
    };
    assert_retry(&target, fixture).await;
}

#[test]
fn completion_error_converts_to_sdk_error() {
    let target_client = client(String::from("http://127.0.0.1:1/v1"));
    let resolve = target_client.deployment_error(
        "nope-xyz",
        CompletionError::Resolve(ResolutionError::MissingProvider {
            model: String::from("nope-xyz"),
        }),
    );
    assert_bad_request(&resolve);
    let deployment = target_client.deployment_error(
        "nope-xyz",
        CompletionError::Deployment(DeploymentError::Resolution {
            source: ResolutionError::MissingProvider {
                model: String::from("nope-xyz"),
            },
        }),
    );
    assert_bad_request(&deployment);
}

#[test]
fn unexpected_completion_error_is_plain() {
    let error = CallError::from(CompletionError::Unexpected);
    assert_eq!(class_name(&error.class), "Exception");
    assert_eq!(
        error.to_string(),
        "the model returned an unexpected completion"
    );
}

#[tokio::test]
async fn target_requires_string_model() {
    let target = SdkAsyncTarget {
        client: client(String::from("http://127.0.0.1:1/v1")),
    };
    let error = target
        .call(serde_json::from_str(r#"{"messages":[]}"#).unwrap(), None)
        .await
        .unwrap_err();
    assert_eq!(class_name(&error.class), "Exception");
    assert_eq!(error.to_string(), "the model value must be a string");
}

#[tokio::test]
async fn targets_reject_unresolvable_model() {
    let shared_client = client(String::from("http://127.0.0.1:1/v1"));
    let async_target = SdkAsyncTarget {
        client: Arc::clone(&shared_client),
    };
    let error = async_target
        .call(unknown_model_request(), None)
        .await
        .unwrap_err();
    assert_bad_request(&error);
    let blocking_target = SdkBlockingTarget {
        client: shared_client,
    };
    let blocking_error = blocking_target
        .call(unknown_model_request(), None)
        .await
        .unwrap_err();
    assert_bad_request(&blocking_error);
}

#[test]
fn blocking_call_answers_from_blocking_thread() {
    let upstream = answer();
    let target = SdkBlockingTarget {
        client: client(format!("http://{}/v1", upstream.address)),
    };
    assert_eq!(target.name(), "completion");
    let (output, input) = mpsc::sync_channel(1);
    let worker = thread::Builder::new()
        .name("blocking-target".to_owned())
        .spawn(move || {
            let runtime = Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                output.send(target.call(request(), None).await).unwrap();
            });
        })
        .unwrap();
    let outcome = input
        .recv_timeout(Duration::from_secs(30))
        .unwrap()
        .unwrap();
    worker.join().unwrap();
    assert_eq!(completion_text(outcome), "Hello");
    assert_sent(&upstream.finish().unwrap());
}

#[tokio::test]
async fn blocking_call_answers_sdk_error() {
    let upstream = failure();
    let target = SdkBlockingTarget {
        client: client(format!("http://{}/v1", upstream.address)),
    };
    let error = target.call(request(), None).await.unwrap_err();
    assert_sdk_error(&error);
    assert_sent(&upstream.finish().unwrap());
}

#[tokio::test]
async fn blocking_retry_answers_after_failure() {
    let fixture = retry_fixture();
    let target = SdkBlockingTarget {
        client: client(format!("http://{}/v1", fixture.address)),
    };
    assert_retry(&target, fixture).await;
}
