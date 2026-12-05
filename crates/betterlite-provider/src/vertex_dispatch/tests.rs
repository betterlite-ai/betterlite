#![cfg(test)]

mod aliases;
mod body;
mod errors;
mod execution;
mod options;
mod seam_errors;
mod timeout;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::str::from_utf8;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::ProxyTrust;
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_core::vertex_completion_dispatch::Route;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch, VertexChatFailure, VertexChatFuture,
    VertexChatRequest, VertexEntry, VertexFrameStream, VertexRejection,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_vertex::cache_create::error::CacheCreateError;
use betterlite_vertex::cache_lookup::error::CacheLookupError;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::gemini_call::error::GeminiCallError;
use betterlite_vertex::gemini_http::call::VertexLlm;
use betterlite_vertex::gemini_request::error::{BodyError, RequestError};
use betterlite_vertex::model_policy::capabilities::{CapabilityKind, ModelCapabilityLookup as _};
use betterlite_vertex::model_policy::error::VertexAiError;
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
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::task::TaskTracker;
use url::Url;

use crate::operation::{OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use crate::vertex_dispatch::convert;
use crate::vertex_dispatch::gemini;
use crate::vertex_dispatch::route::select_route;
use crate::vertex_dispatch::runtime::CatalogLookup;
use crate::vertex_dispatch::{VertexAi, VertexAiRequest, VertexAiResult};

#[derive(Clone)]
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
    Rejected {
        status: u16,
        kind: VertexRejection,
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
        let reply = self.reply.clone();
        Box::pin(async move {
            match reply {
                Reply::Complete { body, headers } => {
                    Ok(VertexChatAnswer::Complete { body, headers })
                }
                Reply::Stream(frame) => {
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
                    status,
                    headers: Box::new(headers),
                    body,
                }),
                Reply::Rejected {
                    status,
                    kind,
                    message,
                } => Err(VertexChatFailure::Rejected {
                    status,
                    kind,
                    message,
                }),
                Reply::Timeout => Err(VertexChatFailure::Timeout),
                Reply::Unsupported(operation) => Err(VertexChatFailure::Unsupported { operation }),
            }
        })
    }
}

fn request(reply: Option<Reply>) -> OperationRequest {
    let runtime = reply.map(|answer| -> Arc<dyn VertexChatDispatch> {
        Arc::new(FakeDispatcher { reply: answer })
    });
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
        project_alias: None,
        location_alias: None,
        credentials_alias: None,
        project_secondary: None,
        location_secondary: None,
        credentials_secondary: None,
        base_model: None,
        api_base: Some(String::from("https://vertex.example")),
        api_key: None,
        timeout: Duration::from_secs(30),
    };
    OperationRequest::VertexAi(VertexAiRequest {
        call: Box::new(call),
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
        .err()
        .expect("no runtime is installed");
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
    let OperationResult::VertexAi(VertexAiResult::Complete {
        body,
        headers: replied,
    }) = result
    else {
        panic!("the complete body decodes as complete");
    };
    assert_eq!(body, br#"{"id":"chatcmpl-1"}"#.to_vec());
    assert_eq!(replied.get(RETRY_AFTER).expect("the header stays"), "7");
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
        .err()
        .expect("the provider failed");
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
    let operation = request(Some(Reply::Rejected {
        status: 400,
        kind: VertexRejection::Credentials,
        message: String::from("the vertex_project option must be a string"),
    }));
    let deployment = deployment();
    let prepared = VertexAi
        .prepare(&operation, &deployment, &catalog())
        .expect("a vertex operation prepares");
    let error = VertexAi
        .execute(&client(), &prepared, &deployment)
        .await
        .err()
        .expect("the request failed");
    let OperationError::Provider { response } = error else {
        panic!("a request failure is answered as a provider error");
    };
    assert_eq!(response.status, 400);
    let body = from_utf8(&response.body).expect("the body is text");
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
        .err()
        .expect("the call timed out");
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
        .err()
        .expect("the route is unsupported");
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation { provider, operation: named }
            if provider == "vertex_ai" && named == "agent_engine"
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
                    expires_at: Some(
                        SystemTime::now()
                            .checked_add(Duration::from_secs(3600))
                            .expect("the expiry adds"),
                    ),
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
    let shared: Arc<CountingExecutor> = Arc::clone(&counting);
    let executor: Arc<dyn CredentialExecutor> = shared;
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
    let streamed_options = convert::options(&streamed).expect("the streamed options encode");
    assert_eq!(streamed_options.get("stream_options"), Some(&asked));
    let plain = ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#)
        .expect("the plain request parses");
    let plain_options = convert::options(&plain).expect("the plain options encode");
    assert_eq!(plain_options.get("stream_options"), None);
    let denied = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    )
    .expect("the denied request parses");
    let denied_options = convert::options(&denied).expect("the denied options encode");
    assert_eq!(denied_options.get("stream_options"), Some(&asked));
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
        VertexChatFailure::Rejected {
            status,
            kind,
            message,
        } => {
            assert_eq!(status, 400);
            assert_eq!(kind, VertexRejection::Body);
            assert_eq!(message, "`messages` must be a list");
        }
        failed @ (VertexChatFailure::Provider { .. }
        | VertexChatFailure::Timeout
        | VertexChatFailure::Transport { .. }
        | VertexChatFailure::Encode { .. }
        | VertexChatFailure::Unsupported { .. }) => {
            panic!("the failure is a rejection, not {failed:?}")
        }
    }
}

fn request_status(failure: VertexChatFailure) -> u16 {
    match failure {
        VertexChatFailure::Rejected { status, .. } => status,
        failed @ (VertexChatFailure::Provider { .. }
        | VertexChatFailure::Timeout
        | VertexChatFailure::Transport { .. }
        | VertexChatFailure::Encode { .. }
        | VertexChatFailure::Unsupported { .. }) => {
            panic!("the failure is a rejection, not {failed:?}")
        }
    }
}

fn call() -> VertexChatRequest {
    VertexChatRequest {
        entry: VertexEntry::Normal,
        model: String::from("gemini-2.5-flash"),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}]}"#)
            .expect("the request parses"),
        project: Some(String::from("oracle-project")),
        location: Some(String::from("us-central1")),
        credentials: Some(SecretString::from(String::from(
            r#"{"type": "authorized_user"}"#,
        ))),
        project_alias: None,
        location_alias: None,
        credentials_alias: None,
        project_secondary: None,
        location_secondary: None,
        credentials_secondary: None,
        base_model: None,
        api_base: Some(String::from("https://vertex.example")),
        api_key: None,
        timeout: Duration::from_secs(30),
    }
}

// LiteLLM pops these kwargs before the handler reads the request, and every other caller field stays
#[test]
fn options_drop_the_keys_the_handler_reads_and_keep_the_rest() {
    let parsed = ChatRequest::parse(
        br#"{"model":"gemini-2.5-flash","messages":[{"role":"user","content":"hi"}],"temperature":0.5,"stream":false}"#,
    )
    .expect("the request parses");
    let options = convert::options(&parsed).expect("the options encode");
    assert_eq!(options.get("messages"), None);
    assert_eq!(options.get("model"), None);
    assert_eq!(options.get("stream"), None);
    assert!(options.contains_key("temperature"));
}

// _update_litellm_params reads the deployment's own fields, which the caller's options never replace
#[test]
fn litellm_params_carry_the_deployments_fields() {
    let params = convert::litellm_params(&call()).expect("the params encode");
    assert_eq!(
        params.get("model"),
        Some(&Json::Text(String::from("gemini-2.5-flash")))
    );
    assert_eq!(
        params.get("api_base"),
        Some(&Json::Text(String::from("https://vertex.example")))
    );
    assert_eq!(
        params.get("vertex_project"),
        Some(&Json::Text(String::from("oracle-project")))
    );
    assert_eq!(
        params.get("vertex_location"),
        Some(&Json::Text(String::from("us-central1")))
    );
    assert_eq!(
        params.get("vertex_credentials"),
        Some(&Json::Text(String::from(r#"{"type": "authorized_user"}"#)))
    );
}

#[test]
fn litellm_params_leave_out_the_fields_the_call_does_not_have() {
    let mut missing = call();
    missing.api_base = Some(String::new());
    missing.project = None;
    missing.location = None;
    missing.credentials = None;
    let params = convert::litellm_params(&missing).expect("the params encode");
    assert_eq!(params.get("api_base"), None);
    assert_eq!(params.get("vertex_project"), None);
    assert_eq!(params.get("vertex_location"), None);
    assert_eq!(params.get("vertex_credentials"), None);
    assert_eq!(
        params.get("model"),
        Some(&Json::Text(String::from("gemini-2.5-flash")))
    );
}

// the router reads base_model before the model name, and the request's own value wins over the deployment's
#[test]
fn litellm_params_carry_the_effective_base_model() {
    let mut deployed = call();
    deployed.base_model = Some(Json::Text(String::from("gemini-2.5-flash")));
    let params = convert::litellm_params(&deployed).expect("the params encode");
    assert_eq!(
        params.get("base_model"),
        Some(&Json::Text(String::from("gemini-2.5-flash")))
    );

    let mut asked = call();
    asked.base_model = Some(Json::Text(String::from("text-bison")));
    asked.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"base_model":"gemini-2.5-pro"}"#,
    )
    .expect("the request parses");
    let asked_params = convert::litellm_params(&asked).expect("the params encode");
    assert_eq!(
        asked_params.get("base_model"),
        Some(&Json::Text(String::from("gemini-2.5-pro")))
    );
}

// a deployment that wrote the secondary alias keeps that name in the params the handler and the alias pops read
#[test]
fn litellm_params_keep_the_model_list_alias_names() {
    let mut aliased = call();
    aliased.project_alias = Some("vertex_ai_project");
    aliased.credentials_alias = Some("vertex_ai_credentials");
    let params = convert::litellm_params(&aliased).expect("the params encode");
    assert_eq!(
        params.get("vertex_ai_project"),
        Some(&Json::Text(String::from("oracle-project")))
    );
    assert_eq!(params.get("vertex_project"), None);
    assert_eq!(
        params.get("vertex_ai_credentials"),
        Some(&Json::Text(String::from(r#"{"type": "authorized_user"}"#)))
    );
    assert_eq!(params.get("vertex_credentials"), None);
    let pinned = convert::pinned(&aliased);
    assert_eq!(
        pinned.options.get("vertex_ai_project"),
        Some(&Json::Text(String::from("oracle-project")))
    );
    assert_eq!(pinned.options.get("vertex_project"), None);
}

// the pinned values are the fallback after the caller's own options, so an empty api_base pins nothing
#[test]
fn pinned_keeps_the_values_the_caller_can_override() {
    let pinned = convert::pinned(&call());
    assert_eq!(
        pinned.options.get("vertex_project"),
        Some(&Json::Text(String::from("oracle-project")))
    );
    assert_eq!(
        pinned.options.get("vertex_location"),
        Some(&Json::Text(String::from("us-central1")))
    );
    assert_eq!(
        pinned.options.get("vertex_credentials"),
        Some(&Json::Text(String::from(r#"{"type": "authorized_user"}"#)))
    );
    assert_eq!(pinned.api_base.as_deref(), Some("https://vertex.example"));
    assert!(pinned.credentials.is_empty());
}

#[test]
fn pinned_leaves_out_the_fields_the_call_does_not_have() {
    let mut empty = call();
    empty.api_base = Some(String::new());
    empty.project = None;
    empty.location = None;
    empty.credentials = None;
    let pinned = convert::pinned(&empty);
    assert_eq!(pinned.options.get("vertex_project"), None);
    assert_eq!(pinned.options.get("vertex_location"), None);
    assert_eq!(pinned.options.get("vertex_credentials"), None);
    assert_eq!(pinned.api_base, None);
}

// a credential source reaches the partner as the same document text the SDK reads
#[test]
fn a_credential_source_is_written_as_its_document() {
    let source = ConfiguredCredentials::from_text(String::from(
        r#"{"type": "service_account", "project_id": "oracle-project", "private_key": "oracle-key", "client_email": "oracle@oracle-project.iam.gserviceaccount.com", "universe_domain": "oracle.example"}"#,
    ))
    .expect("the service account decodes");
    let Json::Text(document) = convert::credential_json(&source) else {
        panic!("the credential document is text");
    };
    let parsed: BTreeMap<String, Json> =
        serde_json::from_str(&document).expect("the document is JSON");
    assert_eq!(
        parsed.get("client_email"),
        Some(&Json::Text(String::from(
            "oracle@oracle-project.iam.gserviceaccount.com"
        )))
    );
    assert_eq!(
        parsed.get("project_id"),
        Some(&Json::Text(String::from("oracle-project")))
    );
}

#[test]
fn a_credential_text_passes_through_unchanged() {
    let text = ConfiguredCredentials::Text(SecretString::from(String::from("{not json")));
    assert_eq!(
        convert::credential_json(&text),
        Json::Text(String::from("{not json"))
    );
}

// LiteLLM raises VertexAIError and the proxy sends its headers with the error response
#[test]
fn a_provider_failure_carries_the_provider_headers() {
    let vertex = VertexAiError {
        status_code: 429,
        message: String::from("slow down"),
        headers: Some(BTreeMap::from([
            (String::from("retry-after"), String::from("3")),
            (String::from("bad header"), String::from("1")),
            (String::from("x-rate-limit"), String::from("not a\nvalue")),
        ])),
    };
    let failure = gemini::provider_failure(&vertex);
    let VertexChatFailure::Provider {
        status,
        headers,
        body,
    } = failure
    else {
        panic!("a provider failure keeps the provider shape");
    };
    assert_eq!(status, 429);
    assert_eq!(
        headers.get(RETRY_AFTER).expect("the retry header stays"),
        "3"
    );
    assert_eq!(headers.len(), 1);
    let text = from_utf8(&body).expect("the body is text");
    assert!(text.contains("\"type\":\"rate_limit_error\""));
}

fn model_catalog(source: &str) -> Arc<ModelCatalog> {
    Arc::new(
        ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).expect("the catalog parses"),
    )
}

// the catalog is read under vertex_ai/<model> first, the key LiteLLM asks the model list for
#[test]
fn the_catalog_lookup_asks_the_qualified_name_first() {
    let lookup = CatalogLookup {
        catalog: model_catalog(
            r#"{
                "vertex_ai/gemini-2.5-flash": {"supports_system_messages": true, "supports_response_schema": false},
                "gemini-2.5-flash": {"supports_system_messages": false, "supports_response_schema": true}
            }"#,
        ),
    };
    let system = lookup
        .supports(
            CapabilityKind::SystemMessages,
            "gemini-2.5-flash",
            "vertex_ai",
        )
        .expect("the qualified entry answers");
    let schema = lookup
        .supports(
            CapabilityKind::ResponseSchema,
            "gemini-2.5-flash",
            "vertex_ai",
        )
        .expect("the qualified entry answers");
    assert!(system);
    assert!(!schema);
}

#[test]
fn the_catalog_lookup_falls_back_to_the_bare_model_name() {
    let lookup = CatalogLookup {
        catalog: model_catalog(
            r#"{"gemini-2.5-pro": {"supports_system_messages": true, "supports_response_schema": true}}"#,
        ),
    };
    let system = lookup
        .supports(
            CapabilityKind::SystemMessages,
            "gemini-2.5-pro",
            "vertex_ai",
        )
        .expect("the bare entry answers");
    assert!(system);
}

#[test]
fn the_catalog_lookup_reports_a_missing_model_by_its_qualified_name() {
    let lookup = CatalogLookup {
        catalog: model_catalog("{}"),
    };
    let error = lookup
        .supports(CapabilityKind::SystemMessages, "missing-model", "vertex_ai")
        .expect_err("no entry answers");
    assert_eq!(
        error.message,
        "the model catalog has no entry for vertex_ai/missing-model"
    );
}

fn litellm(source: &str) -> Extra {
    serde_json::from_str(source).expect("litellm params")
}

fn selected(model: &str, source: &str) -> Route {
    select_route(VertexEntry::Normal, model, &litellm(source)).expect("the route")
}

// B1306 reads the deployment's base_model before every model-name route
#[test]
fn a_gemini_base_model_overrides_the_name_route() {
    assert_eq!(
        selected("claude-3-5-sonnet", r#"{"base_model": "gemini-2.0-flash"}"#),
        Route::Gemini
    );
}

#[test]
fn a_base_model_without_gemini_does_not_override() {
    assert_eq!(
        selected("text-bison", r#"{"base_model": "llama3-70b"}"#),
        Route::Legacy
    );
    assert_eq!(
        selected("gemini-2.0-flash", r#"{"base_model": null}"#),
        Route::Gemini
    );
}

#[test]
fn a_non_text_base_model_names_its_field() {
    let error = select_route(
        VertexEntry::Normal,
        "text-bison",
        &litellm(r#"{"base_model": 5}"#),
    )
    .expect_err("a numeric base_model cannot route");
    let VertexChatFailure::Rejected {
        status,
        kind,
        message,
    } = error
    else {
        panic!("a bad base_model is a rejection");
    };
    assert_eq!(status, 400);
    assert_eq!(kind, VertexRejection::Body);
    assert_eq!(message, "the base_model option must be a string");
}

// the request's own base_model reaches the router through litellm_params and wins over the deployment's
#[test]
fn a_request_base_model_routes_a_non_gemini_name_to_gemini() {
    let mut asked = call();
    asked.model = String::from("text-bison");
    asked.base_model = Some(Json::Text(String::from("text-bison")));
    asked.request = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"base_model":"gemini-2.5-pro"}"#,
    )
    .expect("the request parses");
    let params = convert::litellm_params(&asked).expect("the params encode");
    let route = select_route(VertexEntry::Normal, &asked.model, &params).expect("the route");
    assert_eq!(route, Route::Gemini);

    let mut deployed = call();
    deployed.model = String::from("text-bison");
    deployed.base_model = Some(Json::Text(String::from("gemini-2.0-flash")));
    let deployed_params = convert::litellm_params(&deployed).expect("the params encode");
    let deployed_route =
        select_route(VertexEntry::Normal, &deployed.model, &deployed_params).expect("the route");
    assert_eq!(deployed_route, Route::Gemini);
}

#[test]
fn agent_engine_names_route_before_the_model_names() {
    assert_eq!(
        selected("agent_engine/1234567890", "{}"),
        Route::AgentEngine
    );
}

#[test]
fn numeric_endpoint_ids_with_a_base_take_the_gemini_path() {
    assert_eq!(
        selected("1234567890", r#"{"api_base": "http://10.96.32.8"}"#),
        Route::Gemini
    );
}

#[test]
fn numeric_models_without_a_base_stay_legacy() {
    assert_eq!(selected("1234567890", "{}"), Route::Legacy);
    assert_eq!(selected("1234567890", r#"{"api_base": ""}"#), Route::Legacy);
}

#[rstest]
#[case::meta("meta/")]
#[case::deepseek("deepseek-ai")]
#[case::mistral("mistral")]
#[case::codestral("codestral")]
#[case::jamba("jamba")]
#[case::claude("claude")]
#[case::qwen("qwen")]
#[case::gpt_oss("openai/gpt-oss-")]
#[case::minimax("minimaxai/")]
#[case::moonshot("moonshotai/")]
#[case::zai("zai-org/")]
#[case::google_gemma("google/gemma-")]
fn every_partner_prefix_routes_to_partner(#[case] prefix: &str) {
    assert_eq!(selected(&format!("{prefix}model"), "{}"), Route::Partner);
}

#[test]
fn gemma_paths_route_to_gemma_but_google_gemma_to_partner() {
    assert_eq!(selected("gemma/gemma-3-12b-it", "{}"), Route::Gemma);
    assert_eq!(selected("google/gemma-3-27b-it", "{}"), Route::Partner);
}

#[test]
fn bge_names_route_to_the_legacy_handler() {
    assert_eq!(selected("bge/multilingual-e5", "{}"), Route::Legacy);
    assert_eq!(selected("BGE-large", "{}"), Route::Legacy);
    // the case-insensitive match alone sends a gemini-named model to the legacy handler
    assert_eq!(selected("gemini-bge", "{}"), Route::Legacy);
}

#[rstest]
#[case::xai("xai/grok-4.1-fast")]
#[case::openai_maas("openai/whisper-large-v3")]
fn model_garden_names_route_to_the_garden(#[case] model: &str) {
    assert_eq!(selected(model, "{}"), Route::ModelGarden);
}

#[rstest]
#[case::gemini("gemini-2.0-flash", Route::Gemini)]
#[case::text_bison("text-bison", Route::Legacy)]
#[case::chat_bison("chat-bison@002", Route::Legacy)]
fn gemini_names_and_the_rest_route_by_name(#[case] model: &str, #[case] route: Route) {
    assert_eq!(selected(model, "{}"), route);
}

// the beta entry never asks the classifier, so even an Agent Engine name stays on the Gemini path
#[test]
fn beta_always_takes_the_gemini_route() {
    let route = select_route(VertexEntry::Beta, "agent_engine/1234567890", &litellm("{}"))
        .expect("the beta route");
    assert_eq!(route, Route::Gemini);
}
