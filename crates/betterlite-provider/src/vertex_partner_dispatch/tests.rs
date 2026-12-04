#![cfg(test)]

mod success;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;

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
    let proxy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("an empty proxy environment resolves"),
    );
    let client = ProxiedClient::outbound(&proxy).expect("the proxy client builds");
    ProductionHandlers {
        client,
        credentials: CredentialCache::new(Arc::new(TestClock), Arc::new(TestExecutor)),
    }
}

struct TestClock;

impl CredentialClock for TestClock {
    fn now(&self) -> std::time::SystemTime {
        std::time::SystemTime::UNIX_EPOCH
    }
}

struct TestExecutor;

impl CredentialExecutor for TestExecutor {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials>,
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
        Box::pin(ready(Err(CredentialCacheError::MissingCredentials)))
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
        extra_headers: BTreeMap::new(),
        timeout: None,
    }
}

fn prepare(
    request: VertexPartnerInput,
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexAiError> {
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
        self.calls.lock().expect("the recorder lock").push(arm);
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
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("codestral_fim"))
    }

    fn claude(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("claude"))
    }

    fn openai_like(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("openai_like"))
    }

    fn compatible(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("compatible"))
    }

    fn gemma(
        &self,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("gemma"))
    }

    fn model_garden(
        &self,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("model_garden"))
    }

    fn count_tokens(
        &self,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(self.recorded("count_tokens"))
    }
}

// runs the prepared call through the recorder, which fails with the arm's own 429
async fn dispatched(prepared: &VertexPartnerPrepared) -> (String, u16) {
    let recorder = Recorder::default();
    let Err(error) = execute(prepared, &recorder).await else {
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
    assert_eq!(error.status_code, 400_u16);
    assert_eq!(error.message, "optional_params.stream must be a boolean");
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
    assert_eq!(error.status_code, 500_u16);
}

#[test]
fn unknown_partner_model_is_a_vertex_500() {
    let error = prepare(input("gemini-2.0-flash", "{}"), &ModelCatalog::default())
        .expect_err("gemini is not a partner model");
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(error.message, "Unknown partner model: gemini-2.0-flash");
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

async fn capture_endpoint(route: VertexPartnerRoute, model: &str, params: &str) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local upstream");
    let address = listener.local_addr().expect("local upstream address");
    let endpoint = format!("http://{address}/vertex/{model}");
    let streaming = params.contains(r#""stream":true"#);
    let successful = model.starts_with("claude-")
        || model.starts_with("meta/")
        || model.starts_with("openai/gpt-oss");
    let response_body = match (model.starts_with("claude-"), streaming, successful) {
        (true, true, _) => {
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-6\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        }
        (true, false, _) => {
            r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"hello"}],"model":"claude-sonnet-4-6","stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#
        }
        (false, true, _) => {
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n"
        }
        (false, false, true) => {
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"meta/llama-3.3-70b-instruct-maas","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#
        }
        (false, false, false) => "denied",
    };
    let response_status = if successful || streaming { 200 } else { 429 };
    let mut tasks = tokio::task::JoinSet::new();
    let upstream_model = model.to_owned();
    tasks.spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept upstream request");
        let mut received = Vec::new();
        let mut chunk = [0_u8; 2048];
        while !request_complete(&received) {
            let count = stream.read(&mut chunk).await.expect("read received");
            received.extend_from_slice(&chunk[..count]);
        }
        let request = String::from_utf8(received).expect("request is UTF-8");
        assert!(request.starts_with("POST "));
        assert!(request.contains("HTTP/1.1"));
        assert!(request.contains(&format!("POST /vertex/{upstream_model}")));
        if upstream_model.starts_with("mistral") || upstream_model.starts_with("jamba") {
            assert!(request.starts_with(&format!("POST /vertex/{upstream_model} HTTP/1.1")));
        }
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer partner-token")
        );
        if upstream_model.starts_with("gemma/") {
            assert!(request.contains(r#""@requestFormat":"chatCompletions""#));
        } else if upstream_model.starts_with("claude-") {
            assert!(request.contains(r#""anthropic_version":"vertex-2023-10-16""#));
            assert!(!request.contains(r#""is_vertex_request""#));
        } else {
            assert!(request.contains(&format!(r#""model":"{upstream_model}""#)));
        }
        if upstream_model.starts_with("meta/") && !request.contains(r#""stream":true""#) {
            assert!(request.contains(r#""max_tokens":7""#));
            assert!(!request.contains("max_completion_tokens"));
            assert!(!request.contains("max_retries"));
        }
        if upstream_model.starts_with("mistral")
            || upstream_model.starts_with("jamba")
            || upstream_model.starts_with("codestral")
            || upstream_model.starts_with("openai/")
        {
            assert!(!request.contains("x-deployment-only"));
        }
        let response = format!(
            "HTTP/1.1 {response_status} Fixture\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
            response_body.len(),
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("write failure response");
    });
    let mut request = VertexPartnerInput {
        optional_params: object(params),
        ..routed(route, model)
    };
    if model.starts_with("mistral")
        || model.starts_with("jamba")
        || model.starts_with("codestral")
        || model.starts_with("openai/")
    {
        request.extra_headers.insert(
            String::from("x-deployment-only"),
            String::from("not-forwarded"),
        );
    }
    if model.contains("codestral") {
        request
            .litellm_params
            .insert(String::from("text_completion"), serde_json::json!(true));
    }
    request.api_base = Some(endpoint);
    let handlers = production_handlers();
    seed_credentials(&handlers);
    let catalog = ModelCatalog::default();
    let result = timeout(EXCHANGE_TIMEOUT, completion(request, &catalog, &handlers))
        .await
        .expect("upstream request completes");
    if streaming {
        let VertexPartnerResult::Stream(mut stream) = result.expect("the stream is returned")
        else {
            panic!("the compatible partner returns a stream");
        };
        let chunk = timeout(EXCHANGE_TIMEOUT, stream.next())
            .await
            .expect("the stream yields a chunk")
            .expect("the stream chunk is valid");
        assert!(matches!(
            chunk,
            Some(betterlite_models::decisions::Json::Object(_))
        ));
        let encoded_chunk = serde_json::to_string(&chunk).expect("the stream chunk serializes");
        assert!(encoded_chunk.contains("hello"));
        if model.starts_with("meta/") || model.starts_with("openai/gpt-oss") {
            assert!(encoded_chunk.contains(r#""role":"assistant""#));
        }
    } else if successful {
        let VertexPartnerResult::Chat(reply) = result.expect("the upstream reply is transformed")
        else {
            panic!("a buffered partner returns a chat reply");
        };
        let encoded_reply = serde_json::to_string(&reply).expect("the reply serializes");
        assert!(encoded_reply.contains("hello"));
    } else {
        let error = result.err().expect("the upstream failure is returned");
        assert_eq!(
            error.status_code,
            if route == VertexPartnerRoute::ModelGarden {
                500_u16
            } else {
                429_u16
            }
        );
        match route {
            VertexPartnerRoute::Gemma => assert_eq!(error.message, "Request failed: denied"),
            VertexPartnerRoute::CountTokens => assert_eq!(
                error.message,
                "Token counting request failed with status 429: denied"
            ),
            VertexPartnerRoute::ModelGarden => assert!(error.message.contains("denied")),
            VertexPartnerRoute::Partner => {
                assert_eq!(error.message, "denied");
            }
        }
    }
    tasks
        .join_next()
        .await
        .expect("upstream task exists")
        .expect("upstream fixture completes");
}

fn request_complete(request: &[u8]) -> bool {
    let text = std::str::from_utf8(request).expect("the fixture request is UTF-8");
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
        betterlite_core::api::messages_stream_split::errors::StreamFailure::Unclassified { text }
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
    )
    .await
    .err()
    .expect("the credential executor rejects missing credentials");
    assert_eq!(error.status_code, 500_u16);
    assert_eq!(error.message, "Could not resolve credentials");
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

fn gemma_response() -> betterlite_openai::chat::response::ChatResponse {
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
    assert!(matches!(
        chunk,
        betterlite_models::decisions::Json::Object(_)
    ));
}

#[test]
fn timeout_status_is_408_and_local_failures_are_unclassified() {
    use betterlite_http::proxy::transport_error::TransportError;
    use betterlite_vertex::gemma_call::error::FailureStatus as _;
    use url::Url;

    let error = production_handlers()
        .client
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
