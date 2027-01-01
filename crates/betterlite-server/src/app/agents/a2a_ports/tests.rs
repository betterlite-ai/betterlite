#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::{IntoFuture as _, ready};
use std::io;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::response::{IntoResponse as _, Response};
use betterlite_a2a::completion_bridge::completion::{CompletionCall, CompletionPort as _};
use betterlite_a2a::pydantic_ai_submit::wire::{JsonRpcRequest, RpcParams};
use betterlite_a2a::pydantic_ai_submit::{AgentRequest, AgentResponse, AgentTransport};
use betterlite_a2a::watsonx_credentials::bearer::{TokenClock as _, TokenRequest, TokenTransport};
use betterlite_a2a::watsonx_run::run_api::{RunBody, RunContent, RunMessage};
use betterlite_a2a::watsonx_run::transport::{
    RunFailure, RunLimits, RunRequest, RunTransport, StreamBody,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_aws_endpoints;
use betterlite_config::types::ProxyTrust;
use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::StreamExt as _;
use futures_util::stream::once;
use http::header::CONTENT_TYPE;
use http::{HeaderMap, Method, StatusCode, Uri};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretSlice};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{Instant, advance, sleep};

use super::agentcore::A2aAgentCore;
use super::clock::A2aClock;
use super::completion::A2aCompletion;
use super::error::{A2aCompletionError, A2aPortError};
use super::transports::A2aHttp;
use crate::app::agents::a2a::state::a2a_providers;
use crate::app::inference::completion_target::Client;
use crate::routes::tests::{empty_config, state_for};

mod agentcore_runtime;
mod provider_dispatch;

const AGENT_ANSWER: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"id":"task-1"}}"#;
const RUN_ANSWER: &str = r#"{"run_id":"run-1","status":"completed"}"#;
const TOKEN_ANSWER: &str = r#"{"token":"cp4d-token","expiration":4102444800}"#;
const CHAT_ANSWER: &str = r#"{"id":"chat-1","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
const CHAT_STREAM: &str = "data: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Good\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chat-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" day\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const BAD_REQUEST: &str = r#"{"error":{"message":"messages must not be empty","type":"invalid_request_error","param":null,"code":null}}"#;
const SERVER_ERROR: &str = r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;
const QUICK: Duration = Duration::from_millis(50);
const SLOW: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Seen {
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct Canned {
    answers: Mutex<VecDeque<Response>>,
    delay: Duration,
    seen: Mutex<Vec<Seen>>,
}

async fn served(
    State(canned): State<Arc<Canned>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    canned.seen.lock().unwrap().push(Seen {
        method,
        uri: uri.to_string(),
        headers,
        body: body.to_vec(),
    });
    sleep(canned.delay).await;
    let prepared = canned.answers.lock().unwrap().pop_front();
    prepared.unwrap_or_else(|| StatusCode::GONE.into_response())
}

async fn exchange<A, F, T>(answers: A, delay: Duration, call: F) -> (T, Vec<Seen>)
where
    A: IntoIterator<Item = Response>,
    F: AsyncFnOnce(String) -> T,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let canned = Arc::new(Canned {
        answers: Mutex::new(answers.into_iter().collect()),
        delay,
        seen: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .fallback(served)
        .with_state(Arc::clone(&canned));
    let (stop, stopped) = oneshot::channel::<()>();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move { stopped.await.unwrap_or_default() })
        .into_future();
    let caller = async {
        let result = call(base).await;
        stop.send(()).unwrap_or_default();
        result
    };
    let (result, outcome) = tokio::join!(caller, server);
    outcome.unwrap();
    let seen = mem::take(&mut *canned.seen.lock().unwrap());
    (result, seen)
}

fn only(seen: Vec<Seen>) -> Seen {
    let [sent] = <[Seen; 1]>::try_from(seen).unwrap();
    sent
}

fn respond(status: StatusCode, content_type: &'static str, body: &'static str) -> Response {
    (status, [(CONTENT_TYPE, content_type)], body).into_response()
}

fn cut_short() -> Response {
    let first = once(ready(Ok::<_, io::Error>(Bytes::from_static(
        b"data: first\n\n",
    ))));
    // the pause lets hyper flush the head and the first chunk before the body fails
    let failure = once(async {
        sleep(QUICK).await;
        Err(io::Error::other("the agent hung up"))
    });
    let body = Body::from_stream(first.chain(failure));
    (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn pooled() -> A2aHttp {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    A2aHttp {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
    }
}

fn agent_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("X-Agent-Team".to_owned(), "search".to_owned()),
    ])
}

fn task_poll() -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: "2.0",
        id: "req-1".to_owned(),
        method: "tasks/get",
        params: RpcParams::Get {
            id: "task-1".to_owned(),
        },
    }
}

async fn post_agent(
    http: &A2aHttp,
    base: &str,
    timeout: Duration,
) -> Result<AgentResponse, A2aPortError> {
    let url = format!("{base}/agent");
    let headers = agent_headers();
    let body = task_poll();
    let request = AgentRequest {
        url: &url,
        headers: &headers,
        body: &body,
        timeout,
    };
    AgentTransport::post(http, &request).await
}

#[tokio::test]
async fn agent_post_sends_the_request_and_reads_the_json_answer() {
    let scripted = respond(StatusCode::OK, "application/json", AGENT_ANSWER);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        post_agent(&pooled(), &base, SLOW).await
    })
    .await;
    let response = result.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        response.body,
        serde_json::from_str::<AgentJson>(AGENT_ANSWER).unwrap()
    );
    let sent = only(seen);
    assert_eq!(sent.method, Method::POST);
    assert_eq!(sent.uri, "/agent");
    assert_eq!(sent.headers["content-type"], "application/json");
    assert_eq!(sent.headers["x-agent-team"], "search");
    assert_eq!(
        serde_json::from_slice::<AgentJson>(&sent.body).unwrap(),
        serde_json::to_value(task_poll()).unwrap()
    );
}

#[tokio::test]
async fn agent_post_refuses_an_answer_that_is_not_json() {
    let scripted = respond(StatusCode::OK, "text/plain", "plain words");
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        post_agent(&pooled(), &base, SLOW).await
    })
    .await;
    assert!(matches!(result, Err(A2aPortError::NotJson(_))));
}

#[tokio::test]
async fn agent_post_keeps_a_refused_status_without_reading_its_body() {
    let scripted = respond(StatusCode::SERVICE_UNAVAILABLE, "text/plain", "busy");
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        post_agent(&pooled(), &base, SLOW).await
    })
    .await;
    let response = result.unwrap();
    assert_eq!(response.status, 503);
    assert_eq!(response.body, AgentJson::Null);
}

#[tokio::test]
async fn agent_post_past_its_deadline_is_a_transport_deadline() {
    let scripted = respond(StatusCode::OK, "application/json", AGENT_ANSWER);
    let (result, _seen) = exchange([scripted], SLOW, async |base: String| {
        post_agent(&pooled(), &base, QUICK).await
    })
    .await;
    assert!(matches!(
        result,
        Err(A2aPortError::Transport(TransportError::Deadline(_)))
    ));
}

#[tokio::test]
async fn agent_post_to_a_refused_port_is_a_connect_failure() {
    let closed = RefusedPort::bind().unwrap();
    let result = post_agent(&pooled(), &format!("http://{}", closed.address), SLOW).await;
    assert!(matches!(
        result,
        Err(A2aPortError::Transport(TransportError::Connect(_)))
    ));
}

#[tokio::test]
async fn agent_post_past_the_body_bound_is_refused() {
    let mut http = pooled();
    http.client.limits.body_bytes = 8;
    let scripted = respond(StatusCode::OK, "application/json", AGENT_ANSWER);
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        post_agent(&http, &base, SLOW).await
    })
    .await;
    assert!(matches!(
        result,
        Err(A2aPortError::Transport(TransportError::BodyTooLarge {
            limit: 8
        }))
    ));
}

fn run_body() -> RunBody {
    RunBody {
        agent_id: "wxo-agent".to_owned(),
        message: RunMessage {
            role: "user",
            content: vec![RunContent {
                response_type: "text",
                text: "hello".to_owned(),
            }],
        },
        thread_id: None,
    }
}

fn run_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Authorization".to_owned(), "Bearer cp4d-token".to_owned()),
        ("Accept".to_owned(), "application/json".to_owned()),
    ])
}

#[derive(Clone, Copy)]
enum RunCall {
    Post,
    Get,
    Stream,
}

struct RunOutcome {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

async fn run_call(
    base: &str,
    call: RunCall,
    limits: RunLimits,
) -> Result<RunOutcome, RunFailure<A2aPortError>> {
    let url = format!("{base}/v1/orchestrate/runs");
    let headers = run_headers();
    let body = run_body();
    let request = RunRequest {
        url: &url,
        headers: &headers,
        body: match call {
            RunCall::Post | RunCall::Stream => Some(&body),
            RunCall::Get => None,
        },
        limits,
    };
    let http = pooled();
    let buffered = match call {
        RunCall::Post => RunTransport::post(&http, &request).await?,
        RunCall::Get => RunTransport::get(&http, &request).await?,
        RunCall::Stream => {
            let streamed = RunTransport::post_stream(&http, &request).await?;
            let StreamBody::Chunks(chunks) = streamed.body else {
                panic!("the stream body was not read whole");
            };
            return Ok(RunOutcome {
                status: streamed.status,
                content_type: streamed.content_type,
                body: chunks.concat(),
            });
        }
    };
    Ok(RunOutcome {
        status: buffered.status,
        content_type: String::new(),
        body: buffered.body,
    })
}

const ROOMY: RunLimits = RunLimits {
    timeout: SLOW,
    max_response_bytes: 0x80_0000,
};

#[tokio::test]
async fn run_post_sends_the_run_and_returns_its_answer() {
    let scripted = respond(StatusCode::OK, "application/json", RUN_ANSWER);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        run_call(&base, RunCall::Post, ROOMY).await
    })
    .await;
    let outcome = result.unwrap();
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.body, RUN_ANSWER.as_bytes());
    let sent = only(seen);
    assert_eq!(sent.method, Method::POST);
    assert_eq!(sent.uri, "/v1/orchestrate/runs");
    assert_eq!(sent.headers["authorization"], "Bearer cp4d-token");
    assert_eq!(sent.headers["accept"], "application/json");
    assert_eq!(sent.headers["content-type"], "application/json");
    assert_eq!(
        serde_json::from_slice::<AgentJson>(&sent.body).unwrap(),
        serde_json::to_value(run_body()).unwrap()
    );
}

#[tokio::test]
async fn run_get_sends_no_body() {
    let scripted = respond(StatusCode::OK, "application/json", RUN_ANSWER);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        run_call(&base, RunCall::Get, ROOMY).await
    })
    .await;
    assert_eq!(result.unwrap().body, RUN_ANSWER.as_bytes());
    let sent = only(seen);
    assert_eq!(sent.method, Method::GET);
    assert_eq!(sent.headers["authorization"], "Bearer cp4d-token");
    assert!(sent.body.is_empty());
}

#[tokio::test]
async fn run_stream_returns_the_status_content_type_and_chunks() {
    let scripted = respond(StatusCode::OK, "text/event-stream", "data: first\n\n");
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        run_call(&base, RunCall::Stream, ROOMY).await
    })
    .await;
    let outcome = result.unwrap();
    assert_eq!(outcome.status, 200);
    assert_eq!(outcome.content_type, "text/event-stream");
    assert_eq!(outcome.body, b"data: first\n\n");
    assert_eq!(only(seen).method, Method::POST);
}

#[rstest]
#[case::post(RunCall::Post)]
#[case::get(RunCall::Get)]
#[case::stream(RunCall::Stream)]
#[tokio::test]
async fn run_past_its_deadline_before_headers_is_a_timeout(#[case] call: RunCall) {
    let scripted = respond(StatusCode::OK, "application/json", RUN_ANSWER);
    let limits = RunLimits {
        timeout: QUICK,
        max_response_bytes: 0x80_0000,
    };
    let (result, _seen) = exchange([scripted], SLOW, async |base: String| {
        run_call(&base, call, limits).await
    })
    .await;
    assert!(matches!(result, Err(RunFailure::Timeout)));
}

#[rstest]
#[case::post(RunCall::Post)]
#[case::get(RunCall::Get)]
#[case::stream(RunCall::Stream)]
#[tokio::test]
async fn run_to_a_refused_port_is_a_transport_failure(#[case] call: RunCall) {
    let closed = RefusedPort::bind().unwrap();
    let result = run_call(&format!("http://{}", closed.address), call, ROOMY).await;
    assert!(matches!(
        result,
        Err(RunFailure::Transport(A2aPortError::Transport(
            TransportError::Connect(_)
        )))
    ));
}

#[rstest]
#[case::post(RunCall::Post)]
#[case::get(RunCall::Get)]
#[tokio::test]
async fn run_answer_past_the_bound_is_refused(#[case] call: RunCall) {
    let scripted = respond(StatusCode::OK, "application/json", RUN_ANSWER);
    let limits = RunLimits {
        timeout: SLOW,
        max_response_bytes: 8,
    };
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        run_call(&base, call, limits).await
    })
    .await;
    assert!(matches!(
        result,
        Err(RunFailure::Transport(A2aPortError::Transport(
            TransportError::BodyTooLarge { limit: 8 }
        )))
    ));
}

async fn stream_body(scripted: Response, max_response_bytes: usize) -> StreamBody<A2aPortError> {
    let (result, _seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let url = format!("{base}/v1/orchestrate/runs/stream");
        let headers = run_headers();
        let body = run_body();
        let request = RunRequest {
            url: &url,
            headers: &headers,
            body: Some(&body),
            limits: RunLimits {
                timeout: SLOW,
                max_response_bytes,
            },
        };
        RunTransport::post_stream(&pooled(), &request).await
    })
    .await;
    result.unwrap().body
}

#[tokio::test]
async fn run_stream_past_the_bound_lands_in_the_body() {
    let scripted = respond(StatusCode::OK, "text/event-stream", "data: first\n\n");
    let body = stream_body(scripted, 12).await;
    assert!(matches!(body, StreamBody::TooLarge { max: 12 }));
}

#[tokio::test]
async fn run_stream_at_the_bound_keeps_every_chunk() {
    let scripted = respond(StatusCode::OK, "text/event-stream", "data: first\n\n");
    let StreamBody::Chunks(chunks) = stream_body(scripted, 13).await else {
        panic!("a body of exactly the bound was refused");
    };
    assert_eq!(chunks.concat(), b"data: first\n\n");
}

#[tokio::test]
async fn run_stream_cut_after_its_headers_lands_in_the_body() {
    let body = stream_body(cut_short(), 0x80_0000).await;
    assert!(matches!(
        body,
        StreamBody::ReadFailed(A2aPortError::Read(_))
    ));
}

#[tokio::test]
async fn token_post_sends_the_secret_body_with_its_content_type() {
    let scripted = respond(StatusCode::OK, "application/json", TOKEN_ANSWER);
    let (result, seen) = exchange([scripted], Duration::ZERO, async |base: String| {
        let request = TokenRequest {
            url: format!("{base}/icp4d-api/v1/authorize"),
            content_type: "application/json",
            body: SecretSlice::from(br#"{"username":"admin","api_key":"wxo-key"}"#.to_vec()),
        };
        TokenTransport::post(&pooled(), &request).await
    })
    .await;
    let response = result.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body.expose_secret(), TOKEN_ANSWER.as_bytes());
    let sent = only(seen);
    assert_eq!(sent.method, Method::POST);
    assert_eq!(sent.uri, "/icp4d-api/v1/authorize");
    assert_eq!(sent.headers["content-type"], "application/json");
    assert_eq!(sent.body, br#"{"username":"admin","api_key":"wxo-key"}"#);
}

#[tokio::test(start_paused = true)]
async fn pause_sleeps_for_the_whole_interval() {
    let http = pooled();
    let started = Instant::now();
    AgentTransport::pause(&http, Duration::from_millis(500)).await;
    let agent_pause = started.elapsed();
    RunTransport::pause(&http, Duration::from_millis(500)).await;
    let both = started.elapsed();
    assert!(agent_pause >= Duration::from_millis(500));
    assert!(both >= Duration::from_secs(1));
    assert!(both < Duration::from_millis(1_100));
}

#[tokio::test(start_paused = true)]
async fn clock_counts_from_its_start_and_reads_the_wall_clock() {
    let clock = A2aClock {
        started: Instant::now(),
    };
    advance(Duration::from_secs(5)).await;
    assert_eq!(clock.monotonic(), Duration::from_secs(5));
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let read = u64::try_from(clock.unix_seconds()).unwrap();
    assert!(wall.abs_diff(read) <= 1);
}

fn completion() -> A2aCompletion {
    A2aCompletion {
        client: Arc::new(Client::from_server(&state_for(&empty_config())).unwrap()),
    }
}

fn chat_call(base: &str, stream: bool) -> CompletionCall {
    CompletionCall {
        model: "openai/gpt-4o-mini".to_owned(),
        messages: vec![serde_json::from_str(r#"{"role":"user","content":"hi"}"#).unwrap()],
        stream,
        extra: BTreeMap::from([
            ("api_base".to_owned(), AgentJson::from(format!("{base}/v1"))),
            ("api_key".to_owned(), AgentJson::from("agent-key")),
            ("custom_llm_provider".to_owned(), AgentJson::from("openai")),
        ]),
    }
}

#[tokio::test]
async fn completion_sends_the_agent_params_and_returns_the_answer() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            CHAT_ANSWER,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let response = completion()
        .complete(chat_call(&base, false))
        .await
        .unwrap();
    let choice = response.choices.first().unwrap();
    let content = choice.message.as_ref().unwrap().content.as_deref();
    assert_eq!(content, Some("Hello"));
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer agent-key")
    );
    let fields: AgentJson = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["model"], "gpt-4o-mini");
}

#[tokio::test]
async fn completion_stream_returns_every_chunk() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            CHAT_STREAM,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let chunks: Vec<_> = completion()
        .stream(chat_call(&base, true))
        .await
        .unwrap()
        .collect()
        .await;
    let texts: Vec<String> = chunks
        .into_iter()
        .map(|chunk| {
            chunk
                .unwrap()
                .first_content()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(texts, ["Good", " day"]);
    let sent = upstream.finish().unwrap();
    let fields: AgentJson = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["stream"], true);
}

#[tokio::test]
async fn completion_keeps_a_provider_bad_request_apart() {
    let upstream = serve(
        reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            BAD_REQUEST,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let error = completion()
        .complete(chat_call(&base, false))
        .await
        .unwrap_err();
    assert!(matches!(error, A2aCompletionError::BadRequest(_)));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn completion_reports_a_provider_server_error_as_a_failure() {
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            SERVER_ERROR,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let error = completion()
        .complete(chat_call(&base, false))
        .await
        .unwrap_err();
    assert!(matches!(error, A2aCompletionError::Failed(_)));
    upstream.finish().unwrap();
}

#[rstest]
#[case::environment_only(&[("REQUEST_TIMEOUT", "2")], "", Duration::from_secs(2))]
#[case::yaml_over_environment(
    &[("REQUEST_TIMEOUT", "2")],
    "litellm_settings:\n  request_timeout: 5\n",
    Duration::from_secs(5)
)]
#[case::unset(&[], "", Duration::from_secs(600))]
#[tokio::test]
async fn agentcore_deadline_follows_the_request_timeout(
    #[case] environment: &[(&str, &str)],
    #[case] yaml: &str,
    #[case] expected: Duration,
) {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    let providers = a2a_providers(&state_for(&config)).unwrap();
    assert_eq!(providers.agentcore.timeout, expected);
}

fn agentcore(timeout: Duration) -> A2aAgentCore {
    A2aAgentCore {
        client: pooled().client,
        credentials: state_for(&empty_config()).shared.aws_credentials.clone(),
        configured_bearer: None,
        regions: bedrock_aws_endpoints::Settings::default(),
        timeout,
        now: SystemTime::now,
    }
}

fn texts(pairs: &[(&str, &str)]) -> BTreeMap<String, AgentJson> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), AgentJson::from(*value)))
        .collect()
}
