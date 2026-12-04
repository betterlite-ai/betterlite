#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::ProxyTrust;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatFailure, VertexChatFuture,
    VertexChatRequest, VertexEntry, VertexFrameStream,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_vertex::cache_create::error::CacheCreateError;
use betterlite_vertex::cache_lookup::error::CacheLookupError;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_http::call::VertexLlm;
use betterlite_vertex::gemini_request::error::{BodyError, RequestError};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_refresh::CredentialRefresh;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::HeaderMap;
use http::header::RETRY_AFTER;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use url::Url;

use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use crate::vertex_dispatch::convert;
use crate::vertex_dispatch::gemini;
use crate::vertex_dispatch::{VertexAi, VertexAiRequest, VertexAiResult};

enum Reply {
    Complete {
        body: Vec<u8>,
        headers: HeaderMap,
    },
    Stream(Vec<u8>),
    Provider {
        status: u16,
        headers: HeaderMap,
        body: Vec<u8>,
    },
    Request {
        status: u16,
        message: String,
    },
    Timeout,
    Unsupported(&'static str),
}

struct FakeDispatcher {
    reply: Reply,
}

impl VertexChatDispatch for FakeDispatcher {
    fn dispatch<'call>(&'call self, _call: VertexChatCall<'call>) -> VertexChatFuture<'call> {
        Box::pin(async move {
            match &self.reply {
                Reply::Complete { body, headers } => Ok(VertexChatAnswer::Complete {
                    body: body.clone(),
                    headers: headers.clone(),
                }),
                Reply::Stream(frame) => {
                    let frame = frame.clone();
                    let frames: VertexFrameStream = Box::pin(stream::iter(vec![Ok(frame)]));
                    Ok(VertexChatAnswer::Stream {
                        frames,
                        headers: HeaderMap::new(),
                    })
                }
                Reply::Provider {
                    status,
                    headers,
                    body,
                } => Err(VertexChatFailure::Provider {
                    status: *status,
                    headers: headers.clone(),
                    body: body.clone(),
                }),
                Reply::Request { status, message } => Err(VertexChatFailure::Request {
                    status: *status,
                    message: message.clone(),
                }),
                Reply::Timeout => Err(VertexChatFailure::Timeout),
                Reply::Unsupported(operation) => Err(VertexChatFailure::Unsupported {
                    operation: *operation,
                }),
            }
        })
    }
}

fn request(reply: Option<Reply>) -> OperationRequest {
    let runtime =
        reply.map(|reply| Arc::new(FakeDispatcher { reply }) as Arc<dyn VertexChatDispatch>);
    let call = VertexChatRequest {
        entry: VertexEntry::Normal,
        model: String::from("gemini-2.5-flash"),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#)
            .expect("the request parses"),
        project: Some(String::from("oracle-project")),
        location: Some(String::from("us-central1")),
        credentials: Some(SecretString::from(String::from(
            "{\"type\": \"authorized_user\"}",
        ))),
        api_base: Some(String::from("https://vertex.example")),
        api_key: None,
        timeout: Duration::from_secs(30),
    };
    OperationRequest::VertexAi(VertexAiRequest {
        call,
        settings: VertexDispatchSettings::default(),
        runtime,
    })
}

fn deployment() -> Deployment {
    Deployment {
        model: String::from("vertex_ai/gemini-2.5-flash"),
        api_base: String::from("https://vertex.example"),
        endpoint: Url::parse("https://vertex.example").expect("the endpoint parses"),
        api_key: None,
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        model_id: None,
    }
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("an empty proxy environment resolves"),
    );
    ProxiedClient::outbound(&policy).expect("the proxy client builds")
}

async fn run(reply: Reply) -> (Upstream, PreparedRequest) {
    let operation = request(Some(reply));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let upstream = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect("the fake runtime answers");
    (upstream, prepared)
}

#[tokio::test]
async fn execute_without_a_runtime_reports_the_unavailable_adapter() {
    let operation = request(None);
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect_err("no runtime is installed");
    assert!(matches!(
        error,
        OperationError::UnavailableAdapter { provider } if provider == "vertex_ai"
    ));
}

#[tokio::test]
async fn prepare_keeps_the_call_and_the_settings() {
    let operation = request(None);
    let prepared = VertexAi
        .prepare(&operation, &deployment(), &catalog())
        .expect("the vertex operation prepares");
    let PreparedRequest::VertexAi(vertex) = &prepared else {
        panic!("the prepared request keeps the vertex operation");
    };
    let shown = format!("{vertex:?}");
    assert!(shown.contains("gemini-2.5-flash"));
    assert!(shown.contains("oracle-project"));
    assert!(shown.contains("runtime_installed: false"));
}

#[tokio::test]
async fn complete_answer_round_trips_the_body_and_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, "7".parse().expect("the header value parses"));
    let (upstream, prepared) = run(Reply::Complete {
        body: br#"{"id":"chatcmpl-1"}"#.to_vec(),
        headers,
    })
    .await;
    let Upstream::Buffered(response) = upstream else {
        panic!("a complete answer is buffered");
    };
    assert_eq!(response.status, 200);
    assert_eq!(response.body, br#"{"id":"chatcmpl-1"}"#.to_vec());
    let result = VertexAi
        .decode(&prepared, Upstream::Buffered(response))
        .expect("the answer decodes");
    let OperationResult::VertexAi(VertexAiResult::Complete { body, headers }) = result else {
        panic!("the complete body decodes as complete");
    };
    assert_eq!(body, br#"{"id":"chatcmpl-1"}"#.to_vec());
    assert_eq!(headers.get(RETRY_AFTER).expect("the header stays"), "7");
}

#[tokio::test]
async fn stream_answer_hands_the_frames_to_decode() {
    let (upstream, prepared) = run(Reply::Stream(b"data: one\n\n".to_vec())).await;
    let Upstream::Buffered(response) = upstream else {
        panic!("the framing answer is buffered empty");
    };
    assert!(response.body.is_empty());
    let result = VertexAi
        .decode(&prepared, Upstream::Buffered(response))
        .expect("the answer decodes");
    let OperationResult::VertexAi(VertexAiResult::Stream(mut frames)) = result else {
        panic!("the streamed answer decodes as a stream");
    };
    let frame = frames
        .next()
        .await
        .expect("the frame arrives")
        .expect("the frame is a value");
    assert_eq!(frame, b"data: one\n\n");
}

#[tokio::test]
async fn provider_failure_keeps_the_status_headers_and_body() {
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, "3".parse().expect("the header value parses"));
    let operation = request(Some(Reply::Provider {
        status: 429,
        headers,
        body: br#"{"error":{"message":"slow down"}}"#.to_vec(),
    }));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect_err("the provider failed");
    let OperationError::Provider { response } = error else {
        panic!("a provider failure stays a provider answer");
    };
    assert_eq!(response.status, 429);
    assert_eq!(response.body, br#"{"error":{"message":"slow down"}}"#);
    assert_eq!(
        response.headers.get(RETRY_AFTER).expect("the header stays"),
        "3"
    );
}

#[tokio::test]
async fn request_failure_becomes_a_typed_error_body() {
    let operation = request(Some(Reply::Request {
        status: 400,
        message: String::from("the vertex_project option must be a string"),
    }));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect_err("the request failed");
    let OperationError::Provider { response } = error else {
        panic!("a request failure is answered as a provider error");
    };
    assert_eq!(response.status, 400);
    let body = std::str::from_utf8(&response.body).expect("the body is text");
    assert!(body.contains("\"type\":\"invalid_request_error\""));
    assert!(body.contains("\"code\":\"400\""));
    assert!(body.contains("\"message\":\"the vertex_project option must be a string\""));
}

#[tokio::test]
async fn timeout_failure_is_a_timeout() {
    let operation = request(Some(Reply::Timeout));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect_err("the call timed out");
    assert!(matches!(error, OperationError::Timeout));
}

#[tokio::test]
async fn unsupported_route_names_the_operation() {
    let operation = request(Some(Reply::Unsupported("agent_engine")));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .expect_err("the route is unsupported");
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation { provider, operation }
            if provider == "vertex_ai" && operation == "agent_engine"
    ));
}

// the load_auth and refresh_auth a deployment's runtime holds, counted so a second call shows reuse
struct CountingExecutor {
    loads: AtomicUsize,
    refreshes: AtomicUsize,
}

impl CountingExecutor {
    fn new() -> Self {
        Self {
            loads: AtomicUsize::new(0),
            refreshes: AtomicUsize::new(0),
        }
    }

    fn loaded(&self) -> usize {
        self.loads.load(Ordering::SeqCst)
    }

    fn refreshed(&self) -> usize {
        self.refreshes.load(Ordering::SeqCst)
    }
}

impl CredentialExecutor for CountingExecutor {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            Ok(LoadedCredential {
                credential: Some(Arc::new(CredentialSnapshot {
                    token: Some(SecretString::from(String::from("oracle-access-token"))),
                    state: None,
                    expires_at: Some(SystemTime::now() + Duration::from_secs(3600)),
                    expired: None,
                    valid: None,
                    quota_project_id: None,
                    project_id: Some(String::from("oracle-project")),
                })),
                project: Some(String::from("oracle-project")),
            })
        })
    }

    fn refresh<'borrow>(
        &'borrow self,
        credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(credential.clone()) })
    }
}

// one VertexLlm stands for one deployment's credential state, so the second dispatch reads the first call's credential
#[tokio::test]
async fn a_second_call_through_the_same_deployment_reuses_its_credentials() {
    let counting = Arc::new(CountingExecutor::new());
    let executor: Arc<dyn CredentialExecutor> = Arc::clone(&counting);
    let cache = Arc::new(CredentialCache::new(Arc::new(SystemClock), executor));
    let llm = VertexLlm {
        cache: Arc::clone(&cache),
        refresh: Arc::new(CredentialRefresh::new(cache, TaskTracker::new())),
    };
    let credentials = ConfiguredCredentials::from_text(String::from(
        r#"{"type": "service_account", "project_id": "oracle-project", "private_key": "oracle-key", "client_email": "oracle@oracle-project.iam.gserviceaccount.com", "universe_domain": "oracle.example"}"#,
    ))
    .expect("the service account fixture decodes");
    let first = llm
        .refresh
        .get_access_token_async(Some(&credentials), Some("oracle-project"))
        .await
        .expect("the first call loads the credential");
    let second = llm
        .refresh
        .get_access_token_async(Some(&credentials), Some("oracle-project"))
        .await
        .expect("the second call reads the cached credential");
    assert_eq!(counting.loaded(), 1);
    assert_eq!(counting.refreshed(), 0);
    assert_eq!(first.token.expose_secret(), second.token.expose_secret());
    assert_eq!(first.project, second.project);
}

// the proxy's _stream_usage_tracking_updates: a chat stream asks the provider for usage, even when the caller turned it off
#[test]
fn a_vertex_stream_asks_the_provider_for_usage() {
    let asked = Json::Object(IndexMap::from([(
        String::from("include_usage"),
        Json::Bool(true),
    )]));
    let streamed =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#)
            .expect("the streamed request parses");
    let options = convert::options(&streamed).expect("the streamed options encode");
    assert_eq!(options.get("stream_options"), Some(&asked));
    let plain = ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#)
        .expect("the plain request parses");
    let options = convert::options(&plain).expect("the plain options encode");
    assert_eq!(options.get("stream_options"), None);
    let denied = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    )
    .expect("the denied request parses");
    let options = convert::options(&denied).expect("the denied options encode");
    assert_eq!(options.get("stream_options"), Some(&asked));
}

// LiteLLM's check_cache raises VertexAIError with the list status, and a create that fails keeps the create status
#[test]
fn a_cache_failure_keeps_litellms_status() {
    let listed = gemini::failure(GeminiCallError::Request(RequestError::Cache(
        CacheCreateError::Endpoint {
            source: CacheLookupError::Http {
                status: 500,
                message: String::from("internal list failure"),
            },
        },
    )));
    let created = gemini::failure(GeminiCallError::Request(RequestError::Cache(
        CacheCreateError::Http {
            status: 429,
            message: String::from("slow down"),
        },
    )));
    assert_eq!(request_status(listed), 500);
    assert_eq!(request_status(created), 429);
}

// the create timeout is LiteLLM's 408, and every other cache failure reaches the proxy as a 500
#[test]
fn a_cache_timeout_is_litellms_408() {
    let timed_out = gemini::failure(GeminiCallError::Request(RequestError::Cache(
        CacheCreateError::Timeout {
            source: TransportError::HeadersTooLarge { limit: 1 },
        },
    )));
    let other = gemini::failure(GeminiCallError::Request(RequestError::Cache(
        CacheCreateError::Transport {
            source: TransportError::HeadersTooLarge { limit: 1 },
        },
    )));
    assert_eq!(request_status(timed_out), 408);
    assert_eq!(request_status(other), 500);
}

// the body build fails on the caller's own terms, so its refusal is always a 400 naming the field
#[test]
fn a_body_failure_is_the_callers_400() {
    let failure = gemini::failure(GeminiCallError::Request(RequestError::Body(
        BodyError::Field("messages", "a list"),
    )));
    match failure {
        VertexChatFailure::Request { status, message } => {
            assert_eq!(status, 400);
            assert_eq!(message, "`messages` must be a list");
        }
        other => panic!("the failure is a request error, not {other:?}"),
    }
}

fn request_status(failure: VertexChatFailure) -> u16 {
    match failure {
        VertexChatFailure::Request { status, .. } => status,
        other => panic!("the failure is a request error, not {other:?}"),
    }
}
