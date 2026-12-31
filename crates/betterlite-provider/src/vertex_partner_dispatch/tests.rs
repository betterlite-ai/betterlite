#![cfg(test)]

mod capture;
mod compatible;
mod parity;
mod success;

use capture::capture_endpoint;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::str::from_utf8;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::{Duration, SystemTime};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::{ChatMessage, ChatRequest};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_execution::http::headers::Headers as Protected;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::error::{VertexPartnerCompletionError, VertexPartnerPrepareError};
use super::{
    EndpointCall, HandlerCall, ProductionHandlers, VertexPartnerHandlers, VertexPartnerInput,
    VertexPartnerPrepared, VertexPartnerRequest, VertexPartnerResult, VertexPartnerRoute,
    chat_operation, completion, execute, prepare_with_token,
};
use crate::operation::{ChatOperation, OperationError, OperationRequest};

const TOKEN: &str = "partner-token";
const PROJECT: &str = "partner-project";
const API_BASE: &str = "https://partner.example";
const LOCATION: &str = "us-central1";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

fn production_handlers() -> ProductionHandlers {
    ProductionHandlers {
        credentials: CredentialCache::new(Arc::new(TestClock), Arc::new(TestExecutor)),
    }
}

fn client() -> ProxiedClient {
    let proxy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("an empty proxy environment resolves"),
    );
    ProxiedClient::outbound(&proxy).expect("the proxy client builds")
}

// the deployment's selected client dials the partner call, so a proxy that client configured applies
#[tokio::test]
async fn the_selected_client_dials_the_partner_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(success::exchange(listener, String::from("denied"), 429));
    let environment = BTreeMap::from([(String::from("HTTP_PROXY"), format!("http://{address}"))]);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment)
        .expect("the proxy environment resolves");
    let selected = ProxiedClient::outbound(&Arc::new(policy)).expect("the proxy client builds");
    let handlers = production_handlers();
    seed_credentials(&handlers);
    let mut request = input("claude-sonnet-4-6", "{}");
    request.messages =
        serde_json::from_str::<Vec<ChatMessage>>(r#"[{"role":"user","content":"hello"}]"#)
            .expect("the fixture carries one user message");
    request.api_base = Some(String::from("http://partner.invalid"));
    let error = timeout(
        EXCHANGE_TIMEOUT,
        Box::pin(completion(
            request,
            &ModelCatalog::default(),
            &handlers,
            &selected,
        )),
    )
    .await
    .expect("the proxy answers the partner call")
    .err()
    .expect("the proxy rejects the call");
    assert_eq!(success::execute_error(error).status_code, 429_u16);
    let captured = timeout(EXCHANGE_TIMEOUT, tasks.join_next())
        .await
        .expect("the proxy receives the call")
        .expect("the proxy task runs")
        .expect("the proxy task ends");
    assert!(
        captured.starts_with("POST http://partner.invalid"),
        "{captured}"
    );
}

struct TestClock;

impl CredentialClock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct TestExecutor;

impl CredentialExecutor for TestExecutor {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        panic!("the fixture must use its seeded token without refreshing");
    }
}

fn object(source: &str) -> Object {
    serde_json::from_str(source).expect("the test params are an object")
}

fn input(model: &str, params: &str) -> VertexPartnerInput {
    VertexPartnerInput {
        route: VertexPartnerRoute::Partner,
        model: model.to_owned(),
        messages: Vec::new(),
        optional_params: object(params),
        litellm_params: Object::new(),
        vertex_credentials: None,
        vertex_project: Some(PROJECT.to_owned()),
        vertex_location: Some(LOCATION.to_owned()),
        api_base: Some(API_BASE.to_owned()),
        text_headers: Protected::new(),
        extra_headers: BTreeMap::new(),
        timeout: None,
    }
}

fn prepare(
    request: VertexPartnerInput,
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexPartnerPrepareError> {
    let project = request
        .vertex_project
        .clone()
        .unwrap_or_else(|| PROJECT.to_owned());
    prepare_with_token(
        request,
        AccessToken {
            token: SecretString::from(TOKEN.to_owned()),
            project,
        },
        catalog,
    )
}

fn routed(route: VertexPartnerRoute, model: &str) -> VertexPartnerInput {
    VertexPartnerInput {
        route,
        ..input(model, "{}")
    }
}

// the stage's own Vertex error, whichever stage refused the call
fn vertex_error(error: &VertexPartnerPrepareError) -> &VertexAiError {
    match error {
        VertexPartnerPrepareError::Flag(source)
        | VertexPartnerPrepareError::Model(source)
        | VertexPartnerPrepareError::Target(source) => source,
    }
}

fn arm_name(prepared: &VertexPartnerPrepared) -> &'static str {
    match prepared {
        VertexPartnerPrepared::CodestralFim(_) => "codestral_fim",
        VertexPartnerPrepared::Claude(_) => "claude",
        VertexPartnerPrepared::OpenAiLike(_) => "openai_like",
        VertexPartnerPrepared::Compatible(_) => "compatible",
        VertexPartnerPrepared::Gemma(_) => "gemma",
        VertexPartnerPrepared::ModelGarden(_) => "model_garden",
        VertexPartnerPrepared::CountTokens(_) => "count_tokens",
    }
}

fn handler_call(prepared: &VertexPartnerPrepared) -> Option<&HandlerCall> {
    match prepared {
        VertexPartnerPrepared::CodestralFim(call)
        | VertexPartnerPrepared::Claude(call)
        | VertexPartnerPrepared::OpenAiLike(call)
        | VertexPartnerPrepared::Compatible(call) => Some(call),
        VertexPartnerPrepared::Gemma(_)
        | VertexPartnerPrepared::ModelGarden(_)
        | VertexPartnerPrepared::CountTokens(_) => None,
    }
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<&'static str>>,
}

impl Recorder {
    fn recorded(&self, arm: &'static str) -> Result<VertexPartnerResult, VertexAiError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(arm);
        Err(VertexAiError {
            status_code: 429,
            message: arm.to_owned(),
            headers: None,
        })
    }
}

impl VertexPartnerHandlers for Recorder {
    fn codestral_fim(
        &self,
        _client: &ProxiedClient,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("codestral_fim"))
    }

    fn claude(
        &self,
        _client: &ProxiedClient,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("claude"))
    }

    fn openai_like(
        &self,
        _client: &ProxiedClient,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("openai_like"))
    }

    fn compatible(
        &self,
        _client: &ProxiedClient,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("compatible"))
    }

    fn gemma(
        &self,
        _client: &ProxiedClient,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("gemma"))
    }

    fn model_garden(
        &self,
        _client: &ProxiedClient,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("model_garden"))
    }

    fn count_tokens(
        &self,
        _client: &ProxiedClient,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("count_tokens"))
    }
}

// runs the prepared call through the recorder, which fails with the arm's own 429
async fn dispatched(prepared: &VertexPartnerPrepared) -> (String, u16) {
    let recorder = Recorder::default();
    let Err(error) = execute(prepared, &recorder, &client()).await else {
        panic!("the recorder fails every arm");
    };
    let calls = recorder.calls.lock().expect("the recorder lock");
    assert_eq!(calls.len(), 1);
    (error.message, error.status_code)
}

#[rstest]
#[case::llama("meta/llama-3.3-70b-instruct-maas", "openai_like")]
#[case::deepseek("deepseek-ai/DeepSeek-R1", "openai_like")]
#[case::gpt_oss("openai/gpt-oss-120b-maas", "openai_like")]
#[case::gemma_maas("google/gemma-3-12b-it", "openai_like")]
#[case::mistral("mistral-large@2407", "compatible")]
#[case::jamba("jamba-1.5-large", "compatible")]
#[case::claude("claude-sonnet-4-6", "claude")]
// the OpenAI-shaped handler wins even when the model also names Mistral
#[case::openai_handler_first("llama-mistral-hybrid", "openai_like")]
#[case::openai_handler_first_claude("claude-llama-hybrid", "openai_like")]
#[tokio::test]
async fn selection_dispatches_to_the_partner_arm(#[case] model: &str, #[case] arm: &'static str) {
    let prepared =
        prepare(input(model, "{}"), &ModelCatalog::default()).expect("the partner model prepares");
    assert_eq!(arm_name(&prepared), arm);
    let (dispatched_arm, status) = dispatched(&prepared).await;
    assert_eq!(dispatched_arm, arm);
    assert_eq!(status, 429_u16);
}

#[rstest]
#[case::openai_like(
    "meta/llama-3.3-70b-instruct-maas",
    "https://partner.example/v1/projects/partner-project/locations/us-central1/endpoints/openapi/chat/completions"
)]
#[case::mistral(
    "mistral-large@2407",
    "https://partner.example/v1/projects/partner-project/locations/us-central1/publishers/mistralai/models/mistral-large@2407:rawPredict"
)]
#[case::jamba(
    "jamba-1.5-large",
    "https://partner.example/v1beta1/projects/partner-project/locations/us-central1/publishers/ai21/models/jamba-1.5-large:rawPredict"
)]
#[case::claude(
    "claude-sonnet-4-6",
    "https://partner.example/v1/projects/partner-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-6:rawPredict"
)]
fn partner_url_keeps_the_versioned_model(#[case] model: &str, #[case] expected: &str) {
    let prepared =
        prepare(input(model, "{}"), &ModelCatalog::default()).expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call carries its URL");
    assert_eq!(call.url, expected);
}

#[test]
fn vertex_url_uses_the_captured_partner_base() {
    let prepared = prepare(
        input("meta/llama-3.3-70b-instruct-maas", "{}"),
        &ModelCatalog::default(),
    )
    .expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call carries its URL");
    assert_eq!(
        call.url,
        "https://partner.example/v1/projects/partner-project/locations/us-central1/endpoints/openapi/chat/completions"
    );
}

#[test]
fn claude_stream_url_asks_for_sse() {
    let prepared = prepare(
        input("claude-sonnet-4-6", r#"{"stream": true}"#),
        &ModelCatalog::default(),
    )
    .expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call carries its URL");
    assert!(call.url.ends_with(":streamRawPredict?alt=sse"));
}

#[rstest]
#[case::absent("{}", false)]
#[case::null(r#"{"stream": null}"#, false)]
#[case::disabled(r#"{"stream": false}"#, false)]
#[case::enabled(r#"{"stream": true}"#, true)]
fn stream_is_normalized_and_written_back(#[case] params: &str, #[case] expected: bool) {
    let prepared = prepare(input("claude-sonnet-4-6", params), &ModelCatalog::default())
        .expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call");
    assert_eq!(
        call.optional_params.get("stream"),
        Some(&serde_json::json!(expected))
    );
}

#[test]
fn stream_of_a_wrong_type_names_the_field() {
    let error = prepare(
        input("claude-sonnet-4-6", r#"{"stream": "yes"}"#),
        &ModelCatalog::default(),
    )
    .expect_err("a text stream flag is refused");
    let vertex = vertex_error(&error);
    assert_eq!(vertex.status_code, 400_u16);
    assert_eq!(vertex.message, "optional_params.stream must be a boolean");
}

#[rstest]
#[case::codestral_fim("codestral@2405", r#"{"text_completion": true}"#, true)]
#[case::codestral_chat("codestral@2405", r#"{"text_completion": false}"#, false)]
#[case::codestral_absent("codestral@2405", "{}", false)]
#[case::mistral_fim_flag("mistral-large@2407", r#"{"text_completion": true}"#, false)]
fn codestral_fim_selection(#[case] model: &str, #[case] params: &str, #[case] fim: bool) {
    let mut request = input(model, "{}");
    request.litellm_params = object(params);
    let prepared = prepare(request, &ModelCatalog::default()).expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call");
    let stripped = model.split('@').next().expect("a version suffix");
    assert_eq!(call.model, stripped);
    if fim {
        assert_eq!(arm_name(&prepared), "codestral_fim");
        assert_eq!(
            call.optional_params.get("model"),
            Some(&serde_json::json!(stripped))
        );
    } else {
        assert_eq!(arm_name(&prepared), "compatible");
        assert!(!call.optional_params.contains_key("model"));
    }
}

fn with_credentials(route: VertexPartnerRoute, model: &str) -> VertexPartnerPrepared {
    let mut request = routed(route, model);
    request
        .extra_headers
        .insert(String::from("x-mcp-auth"), String::from("direct-sentinel"));
    request.text_headers = serde_json::from_str(
        r#"{"x-trace":"visible","Cookie":"credential-sentinel","Authorization":"untrusted","x-scope":"first","X-Scope":"second"}"#,
    ).unwrap();
    let prepared = prepare(request, &ModelCatalog::default()).unwrap();
    let debug = format!("{prepared:?}");
    assert!(!debug.contains("credential-sentinel"));
    assert!(!debug.contains("direct-sentinel"));
    assert!(!debug.contains(TOKEN));
    prepared
}

#[rstest]
#[case::gemma(VertexPartnerRoute::Gemma, "gemma")]
#[case::garden(VertexPartnerRoute::ModelGarden, "model_garden")]
fn endpoint_debug_omits_caller_credentials(#[case] route: VertexPartnerRoute, #[case] model: &str) {
    let prepared = with_credentials(route, model);
    assert_eq!(arm_name(&prepared), model);
}

#[rstest]
#[case::llama("meta/llama-3.3-70b-instruct-maas", String::from("untrusted"))]
#[case::claude("claude-sonnet-4-6", format!("Bearer {TOKEN}"))]
fn prepared_headers_stay_secret(#[case] model: &str, #[case] authorization: String) {
    let prepared = with_credentials(VertexPartnerRoute::Partner, model);
    let call = handler_call(&prepared).unwrap();
    assert!(!call.headers.contains_key("Cookie"));
    assert!(call.text_headers.contains_key("Cookie"));
    let headers = call.wire_headers();
    assert_eq!(headers["Cookie"], "credential-sentinel");
    assert_eq!(headers["x-trace"], "visible");
    assert_eq!(headers["Authorization"], authorization);
    let values: Vec<_> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-scope"))
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(values, ["first", "second"]);
}

#[test]
fn claude_headers_are_fresh_and_authorized() {
    let shared = BTreeMap::from([("x-shared".to_owned(), "kept".to_owned())]);
    let mut request = input("claude-sonnet-4-6", "{}");
    request.extra_headers = shared.clone();
    let prepared = prepare(request, &ModelCatalog::default()).expect("the partner prepares");
    let call = handler_call(&prepared).expect("a partner call");
    let authorization = format!("Bearer {TOKEN}");
    let kept = "kept".to_owned();
    assert_eq!(call.headers.get("Authorization"), Some(&authorization));
    assert_eq!(call.headers.get("x-shared"), Some(&kept));
    assert_eq!(shared.len(), 1);
    assert!(!shared.contains_key("Authorization"));
    let debug = format!("{call:?}");
    assert!(!debug.contains(TOKEN));
    assert!(debug.contains("Authorization"));
}

#[test]
fn claude_request_carries_vertex_body_flags() {
    let prepared = prepare(input("claude-sonnet-4-6", "{}"), &ModelCatalog::default())
        .expect("the partner prepares");
    let call = handler_call(&prepared).expect("a partner call");
    assert_eq!(
        call.optional_params.get("anthropic_version"),
        Some(&serde_json::json!("vertex-2023-10-16"))
    );
    assert_eq!(
        call.optional_params.get("is_vertex_request"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn a_missing_project_is_a_vertex_500() {
    let mut request = input("claude-sonnet-4-6", "{}");
    request.vertex_project = Some(String::new());
    let error = prepare(request, &ModelCatalog::default()).expect_err("the URL needs a project");
    assert_eq!(vertex_error(&error).status_code, 500_u16);
}

#[test]
fn unknown_partner_model_is_a_vertex_500() {
    let error = prepare(input("gemini-2.0-flash", "{}"), &ModelCatalog::default())
        .expect_err("gemini is not a partner model");
    let vertex = vertex_error(&error);
    assert_eq!(vertex.status_code, 500_u16);
    assert_eq!(vertex.message, "Unknown partner model: gemini-2.0-flash");
}

#[rstest]
#[case::gemma(VertexPartnerRoute::Gemma, "gemma")]
#[case::model_garden(VertexPartnerRoute::ModelGarden, "model_garden")]
#[case::count_tokens(VertexPartnerRoute::CountTokens, "count_tokens")]
#[tokio::test]
async fn each_route_is_a_distinct_operation_arm(
    #[case] route: VertexPartnerRoute,
    #[case] arm: &'static str,
) {
    let prepared = prepare(
        routed(route, "gemma/gemma-3-12b-it"),
        &ModelCatalog::default(),
    )
    .expect("the route prepares");
    assert_eq!(arm_name(&prepared), arm);
    let (dispatched_arm, status) = dispatched(&prepared).await;
    assert_eq!(dispatched_arm, arm);
    assert_eq!(status, 429_u16);
}

fn request_complete(request: &[u8]) -> bool {
    let text = from_utf8(request).expect("the fixture request is UTF-8");
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    let length = head
        .lines()
        .find_map(content_length)
        .expect("content length header");
    body.len() >= length
}

fn content_length(line: &str) -> Option<usize> {
    line.to_ascii_lowercase()
        .strip_prefix("content-length: ")?
        .parse::<usize>()
        .ok()
}

#[tokio::test]
async fn gemma_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::Gemma, "gemma/gemma-3-12b-it", "{}").await;
}

#[tokio::test]
async fn model_garden_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::ModelGarden, "openai/123", "{}").await;
}

#[tokio::test]
async fn openai_like_partner_reaches_the_captured_upstream() {
    capture_endpoint(
        VertexPartnerRoute::Partner,
        "meta/llama-3.3-70b-instruct-maas",
        r#"{"max_completion_tokens":7,"max_retries":2}"#,
    )
    .await;
}

#[tokio::test]
async fn openai_like_stream_reaches_the_captured_upstream() {
    capture_endpoint(
        VertexPartnerRoute::Partner,
        "meta/llama-3.3-70b-instruct-maas",
        r#"{"stream":true}"#,
    )
    .await;
}

#[tokio::test]
async fn gpt_oss_partner_uses_its_openai_parameter_policy() {
    capture_endpoint(
        VertexPartnerRoute::Partner,
        "openai/gpt-oss-120b-maas",
        r#"{"max_completion_tokens":7,"max_retries":2}"#,
    )
    .await;
}

#[rstest]
#[case::mistral("mistral-large")]
#[case::jamba("jamba-1.5-large")]
#[case::claude("claude-sonnet-4-6")]
#[tokio::test]
async fn partner_handlers_reach_the_captured_upstream(#[case] model: &str) {
    capture_endpoint(VertexPartnerRoute::Partner, model, "{}").await;
}

#[tokio::test]
async fn claude_stream_reaches_the_captured_upstream() {
    capture_endpoint(
        VertexPartnerRoute::Partner,
        "claude-sonnet-4-6",
        r#"{"stream":true}"#,
    )
    .await;
}

#[tokio::test]
async fn count_tokens_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::CountTokens, "mistral-large", "{}").await;
}

#[tokio::test]
async fn codestral_fim_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::Partner, "codestral", "{}").await;
}

#[tokio::test]
async fn mistral_stream_reaches_the_captured_upstream() {
    capture_endpoint(
        VertexPartnerRoute::Partner,
        "mistral-large",
        r#"{"stream":true}"#,
    )
    .await;
}

#[test]
fn stream_failures_keep_the_upstream_error_text() {
    let failure = super::compatible::stream_failure("upstream disconnected");
    assert!(matches!(
        failure,
        StreamFailure::Unclassified { text }
            if text == "upstream disconnected"
    ));
}

#[test]
fn unsupported_operation() {
    let unsupported = chat_operation(&OperationRequest::VertexPartner(VertexPartnerRequest))
        .expect_err("the partner envelope is not a chat operation");
    assert!(matches!(
        unsupported,
        OperationError::UnsupportedOperation { operation, .. } if operation == "provider endpoint"
    ));
    let request: ChatRequest = serde_json::from_str(r#"{"messages": []}"#).expect("a chat request");
    let chat = OperationRequest::Chat(Box::new(ChatOperation {
        model: "meta/llama-3.3-70b-instruct-maas".to_owned(),
        request,
        control: ControlOptions::new(None).expect("no control options"),
    }));
    assert_eq!(
        chat_operation(&chat)
            .expect("a chat operation is accepted")
            .model,
        "meta/llama-3.3-70b-instruct-maas"
    );
}

#[tokio::test]
async fn completion_resolves_credentials_before_selecting_a_handler() {
    let handlers = production_handlers();
    let error = completion(
        input("claude-sonnet-4-6", "{}"),
        &ModelCatalog::default(),
        &handlers,
        &client(),
    )
    .await
    .err()
    .expect("the credential executor rejects missing credentials");
    assert!(matches!(
        &error,
        VertexPartnerCompletionError::Credentials(CredentialCacheError::MissingCredentials)
    ));
    assert_eq!(error.to_string(), "Could not resolve credentials");
}

#[test]
fn internal_failures_become_vertex_500_errors() {
    let error = super::http::internal_error("bad response body");
    assert_eq!(error.status_code, 500);
    assert_eq!(error.message, "bad response body");
}

#[test]
fn environment_uses_the_partner_clock() {
    let before = chrono::Utc::now();
    let logging =
        super::logging::PartnerLogging::new("partner-model").expect("logging state is built");
    let environment = logging.resources.environment();
    let after = chrono::Utc::now();
    assert!(environment.now >= before);
    assert!(environment.now <= after);
}

fn gemma_response() -> ChatResponse {
    serde_json::from_str(
        r#"{"id":"chatcmpl-gemma","object":"chat.completion","created":1,"model":"gemma-3-12b-it","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#,
    )
    .expect("a valid chat reply")
}

#[tokio::test]
async fn gemma_factory_turns_a_reply_into_a_stream() {
    use betterlite_vertex::gemma_envelope::response::SingleResponseStreamFactory as _;

    let mut stream = super::gemma::GemmaFactory
        .wrap_single_response(&gemma_response())
        .expect("a reply can become a stream");
    let chunk = stream
        .next()
        .await
        .expect("the stream reads")
        .expect("the reply makes a chunk");
    assert!(matches!(chunk, Json::Object(_)));
}

#[test]
fn timeout_status_is_408_and_local_failures_are_unclassified() {
    use betterlite_http::proxy::transport_error::TransportError;
    use betterlite_vertex::gemma_call::error::FailureStatus as _;
    use url::Url;

    let error = client()
        .client
        .get("http://[::1")
        .build()
        .expect_err("the invalid URL creates a reqwest error");
    let timeout = super::gemma::GemmaPostFailure::Transport(TransportError::Deadline(error));
    assert_eq!(timeout.status_code(), Some(408));
    let invalid_url =
        super::gemma::GemmaPostFailure::Url(Url::parse("::").expect_err("an invalid URL"));
    assert_eq!(invalid_url.status_code(), None);
}

fn seed_credentials(handlers: &ProductionHandlers) {
    use betterlite_vertex::token_cache::key::CredentialKey;
    use betterlite_vertex::token_cache::record::CacheRecord;
    use betterlite_vertex::token_cache::state::TokenState;

    handlers.credentials.store_record(
        CredentialKey::new(None, Some(PROJECT)),
        CacheRecord::Paired {
            credential: Arc::new(CredentialSnapshot {
                token: Some(SecretString::from(TOKEN)),
                state: Some(TokenState::Fresh),
                expires_at: None,
                expired: Some(false),
                valid: Some(true),
                quota_project_id: None,
                project_id: Some(PROJECT.to_owned()),
            }),
            project: Some(PROJECT.to_owned()),
        },
    );
}

#[test]
fn claude_reasoning_uses_the_bundled_tokenizer() {
    use betterlite_anthropic::usage::ReasoningTokenCounter as _;
    let counter = super::claude::reasoning_counter().unwrap();
    assert_eq!(counter.count_reasoning_tokens("hello world").unwrap(), 2);
    assert_eq!(counter.count_reasoning_tokens("").unwrap(), 0);
}
