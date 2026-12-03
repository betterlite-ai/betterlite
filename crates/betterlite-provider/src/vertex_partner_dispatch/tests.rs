#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Mutex;
use std::time::Duration;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::token_cache::probe::AccessToken;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{
    EndpointCall, HandlerCall, VertexPartnerHandlers, VertexPartnerInput, VertexPartnerPrepared,
    VertexPartnerRequest, VertexPartnerResult, VertexPartnerRoute, chat_operation, execute,
    prepare,
};
use crate::operation::{ChatOperation, OperationError, OperationRequest};

const TOKEN: &str = "partner-token";
const PROJECT: &str = "partner-project";
const API_BASE: &str = "https://partner.example";
const LOCATION: &str = "us-central1";
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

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
        access_token: AccessToken {
            token: SecretString::from(TOKEN.to_owned()),
            project: PROJECT.to_owned(),
        },
        vertex_project: None,
        vertex_location: Some(LOCATION.to_owned()),
        api_base: Some(API_BASE.to_owned()),
        extra_headers: BTreeMap::new(),
        timeout: None,
    }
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
        Some(&Value::Bool(expected))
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
    let prepared = prepare(input(model, params), &ModelCatalog::default())
        .expect("the partner model prepares");
    let call = handler_call(&prepared).expect("a partner call");
    let stripped = model.split('@').next().expect("a version suffix");
    assert_eq!(call.model, stripped);
    if fim {
        assert_eq!(arm_name(&prepared), "codestral_fim");
        assert_eq!(
            call.optional_params.get("model"),
            Some(&Value::String(stripped.to_owned()))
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
}

#[test]
fn claude_request_carries_vertex_body_flags() {
    let prepared = prepare(input("claude-sonnet-4-6", "{}"), &ModelCatalog::default())
        .expect("the partner prepares");
    let call = handler_call(&prepared).expect("a partner call");
    assert_eq!(
        call.optional_params.get("anthropic_version"),
        Some(&Value::String("vertex-2023-10-16".to_owned()))
    );
    assert_eq!(
        call.optional_params.get("is_vertex_request"),
        Some(&Value::Bool(true))
    );
}

#[test]
fn a_missing_project_is_a_vertex_500() {
    let mut request = input("claude-sonnet-4-6", "{}");
    request.access_token = AccessToken {
        token: SecretString::from(TOKEN.to_owned()),
        project: String::new(),
    };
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

struct EndpointCapture;

impl EndpointCapture {
    async fn post(&self, call: &EndpointCall) -> Result<VertexPartnerResult, VertexAiError> {
        let url = call.api_base.as_deref().expect("the endpoint URL is set");
        let parsed = url::Url::parse(url).expect("the endpoint URL parses");
        let host = parsed.host_str().expect("the endpoint has a host");
        let port = parsed
            .port_or_known_default()
            .expect("the endpoint has a port");
        let mut stream = tokio::net::TcpStream::connect((host, port))
            .await
            .expect("the local upstream accepts a connection");
        let body = serde_json::json!({
            "model": &call.model,
            "messages": &call.messages,
            "optional_params": &call.optional_params,
        });
        let encoded = serde_json::to_vec(&body).expect("the endpoint body serializes");
        let path = if parsed.path().is_empty() {
            "/"
        } else {
            parsed.path()
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            call.access_token.token.expose_secret(),
            encoded.len(),
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the request headers are written");
        stream
            .write_all(&encoded)
            .await
            .expect("the request body is written");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("the upstream response is read");
        let response = String::from_utf8(response).expect("the response is UTF-8");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("the response has headers and a body");
        let status_code = head
            .split_whitespace()
            .nth(1)
            .expect("the response status exists")
            .parse::<u16>()
            .expect("the response status is numeric");
        if status_code >= 400_u16 {
            return Err(VertexAiError {
                status_code,
                message: body.to_owned(),
                headers: None,
            });
        }
        Err(VertexAiError {
            status_code: 500_u16,
            message: "the test upstream unexpectedly succeeded".to_owned(),
            headers: None,
        })
    }
}

impl VertexPartnerHandlers for EndpointCapture {
    fn codestral_fim(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(Err(VertexAiError {
            status_code: 500_u16,
            message: "unexpected partner arm".to_owned(),
            headers: None,
        }))
    }

    fn claude(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(Err(VertexAiError {
            status_code: 500_u16,
            message: "unexpected partner arm".to_owned(),
            headers: None,
        }))
    }

    fn openai_like(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(Err(VertexAiError {
            status_code: 500_u16,
            message: "unexpected partner arm".to_owned(),
            headers: None,
        }))
    }

    fn compatible(
        &self,
        _call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(Err(VertexAiError {
            status_code: 500_u16,
            message: "unexpected partner arm".to_owned(),
            headers: None,
        }))
    }

    fn gemma(
        &self,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        self.post(call)
    }

    fn model_garden(
        &self,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        self.post(call)
    }

    fn count_tokens(
        &self,
        _call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send {
        ready(Err(VertexAiError {
            status_code: 500_u16,
            message: "unexpected partner arm".to_owned(),
            headers: None,
        }))
    }
}

async fn capture_endpoint(route: VertexPartnerRoute, model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local upstream");
    let address = listener.local_addr().expect("local upstream address");
    let endpoint = format!("http://{address}/vertex/{model}");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept upstream request");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 2048];
        loop {
            let count = stream.read(&mut chunk).await.expect("read request");
            request.extend_from_slice(&chunk[..count]);
            let text = String::from_utf8_lossy(&request);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse::<usize>()
                            .ok()
                    })
                    .expect("content length header");
                if body.len() >= length {
                    break;
                }
            }
        }
        let request = String::from_utf8(request).expect("request is UTF-8");
        assert!(request.starts_with(&format!("POST /vertex/{model} HTTP/1.1")));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer partner-token")
        );
        assert!(request.contains(&format!(r#""model":"{model}""#)));
        let response = b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 6\r\nconnection: close\r\n\r\ndenied";
        stream
            .write_all(response)
            .await
            .expect("write failure response");
    });
    let mut request = routed(route, model);
    request.api_base = Some(endpoint);
    let prepared = prepare(request, &ModelCatalog::default()).expect("the endpoint prepares");
    let result = timeout(EXCHANGE_TIMEOUT, execute(&prepared, &EndpointCapture))
        .await
        .expect("upstream request completes");
    let error = result.expect_err("the upstream failure is returned");
    assert_eq!(error.status_code, 429_u16);
    assert_eq!(error.message, "denied");
    server.await.expect("upstream fixture completes");
}

#[tokio::test]
async fn gemma_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::Gemma, "gemma/gemma-3-12b-it").await;
}

#[tokio::test]
async fn model_garden_reaches_the_captured_upstream() {
    capture_endpoint(VertexPartnerRoute::ModelGarden, "openai/123").await;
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
