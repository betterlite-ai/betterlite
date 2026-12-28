use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_prompts::arguments::json::Object;
use futures_util::future::join;
use rcgen::{CertificateParams, KeyPair};
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

use super::{ErrorEnvelope, MockEmbeddingReply, azure_composition, embedding_routes};
use crate::routes::tests::executor_and_shared;
use crate::server::chat_setup::provider_call::{CallError, embedding::provider_embedding};
use crate::state::ServerState;

const SAGEMAKER: &str = "runtime.sagemaker.eu-west-1.amazonaws.com";
const AWS: &str = "aws_region_name: eu-west-1, aws_access_key_id: route-access, aws_secret_access_key: route-secret";
const TEXT: &str = r#"{"model":"emb","input":"hello"}"#;
const HUB: &str = r#"{"model":"emb","input":["hello there","world"],"input_type":"rerank","wait_for_model":true,"headers":{"x-call":"one","x-replaced":"old"},"extra_headers":{"x-replaced":"two"}}"#;
const FOUNDRY: &str = r#"{"data":[{"index":0,"object":"embedding","embedding":[0.25,0.5]}],"usage":{"prompt_tokens":4,"total_tokens":4}}"#;

fn gateway(
    params: &str,
    settings: &str,
    environment: BTreeMap<String, String>,
    resolve: Option<SocketAddr>,
) -> Router {
    let source = format!(
        "model_list:\n - model_name: other\n   litellm_params: {{model: openai/other}}\n - model_name: emb\n   litellm_params: {{timeout: 5, {params}}}\nlitellm_settings: {{{settings}}}\n"
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let (mut executor, mut shared) = executor_and_shared(&config, environment.clone(), None);
    shared.live_secrets.environment = Arc::new(Mutex::new(environment));
    if let Some(address) = resolve {
        let id = &executor.deployments[1].model_id;
        let clients = Arc::make_mut(&mut executor.client.deployments);
        clients.get_mut(id).unwrap().client = base_builder()
            .no_proxy()
            .tls_danger_accept_invalid_certs(true)
            .resolve(SAGEMAKER, address)
            .build()
            .unwrap();
        executor.client.network_mock = true;
    }
    let executor = Arc::new(executor);
    let state = ServerState::new(&config, Arc::clone(&executor), Arc::new(shared));
    embedding_routes(executor, None, None, state.embedding_runtimes())
}

async fn post(router: Router, body: &'static str, expected: StatusCode) -> Vec<u8> {
    let request = Request::post("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(status, expected, "{bytes:?}");
    bytes.to_vec()
}

fn check_reply(bytes: &[u8], tokens: (u64, u64, u64)) {
    let result: MockEmbeddingReply = serde_json::from_slice(bytes).unwrap();
    assert_eq!(result.model, "emb");
    assert_eq!(result.object, "list");
    assert_eq!(result.data.len(), 1);
    let item = &result.data[0];
    assert_eq!(item.object, "embedding");
    assert_eq!(item.index, 0);
    assert_eq!(item.embedding, [0.25_f64, 0.5_f64]);
    let usage = result.usage;
    assert_eq!((usage.prompt, usage.completion, usage.total), tokens);
}

fn check_body(received: &str, expected: &str) {
    let actual: Object = serde_json::from_str(received).unwrap();
    let wanted: Object = serde_json::from_str(expected).unwrap();
    assert_eq!(actual, wanted);
}

#[tokio::test]
async fn foundry_text_uses_deployment_and_projects_token_header() {
    let service = serve(
        reply("200 OK", &[("num_tokens", "7")], FOUNDRY),
        Duration::ZERO,
    )
    .unwrap();
    let params = format!(
        "model: azure_ai/org/embed, api_key: own, api_base: http://{}/v1",
        service.address
    );
    let router = gateway(
        &params,
        "api_key: other, api_base: http://127.0.0.1:1",
        BTreeMap::new(),
        None,
    );
    let answer = post(
        router,
        r#"{"model":"emb","input":"hello","dimensions":2,"input_type":"query","user":null,"custom":null,"_litellm_private":"ignored","aws_access_key_id":"ignored","api_key":"ignored","azure_ad_token":"ignored"}"#,
        StatusCode::OK,
    )
    .await;
    check_reply(&answer, (7, 0, 4));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer own"));
    check_body(
        &sent.body,
        r#"{"model":"org/embed","input":["hello"],"dimensions":2,"input_type":"query"}"#,
    );
}

#[tokio::test]
async fn foundry_image_uses_environment_and_image_adapter() {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let environment = BTreeMap::from([
        (
            "AZURE_AI_API_BASE".to_owned(),
            format!("http://{}", service.address),
        ),
        ("AZURE_AI_API_KEY".to_owned(), "environment".to_owned()),
    ]);
    let router = gateway("model: azure_ai/embed", "", environment, None);
    let answer = post(
        router,
        r#"{"model":"emb","input":["data:image/png;base64,aGVsbG8="],"truncate":"END"}"#,
        StatusCode::OK,
    )
    .await;
    check_reply(&answer, (4, 0, 4));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /images/embeddings HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer environment"));
    check_body(
        &sent.body,
        r#"{"input":[{"image":"data:image/png;base64,aGVsbG8="}],"truncate":"END"}"#,
    );
}

#[rstest]
#[case::global(", api_key: global", "global")]
#[case::entra("", "entra")]
#[tokio::test]
async fn foundry_global_base_and_key_fallback(#[case] key: &str, #[case] expected: &str) {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let settings = format!("api_base: http://{}/v1{key}", service.address);
    let environment = BTreeMap::from([("AZURE_AD_TOKEN".to_owned(), "entra".to_owned())]);
    let router = gateway("model: azure_ai/embed", &settings, environment, None);
    check_reply(&post(router, TEXT, StatusCode::OK).await, (4, 0, 4));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    assert!(
        sent.head
            .contains(&format!("authorization: Bearer {expected}"))
    );
}

#[tokio::test]
async fn foundry_uses_only_the_selected_deployments_entra_token() {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let params = format!(
        "model: azure_ai/embed, api_base: http://{}, azure_ad_token: selected",
        service.address
    );
    let environment = BTreeMap::from([("AZURE_AD_TOKEN".to_owned(), "other".to_owned())]);
    let router = gateway(&params, "", environment, None);
    check_reply(&post(router, TEXT, StatusCode::OK).await, (4, 0, 4));
    let sent = service.finish().unwrap();
    assert!(sent.head.contains("authorization: Bearer selected"));
    check_body(&sent.body, r#"{"model":"embed","input":["hello"]}"#);
}

#[tokio::test]
async fn bedrock_signs_titan_single_text_and_maps_options() {
    let body = r#"{"embeddingsByType":{"binary":[0.25,0.5]},"inputTextTokenCount":9}"#;
    let service = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let params = format!(
        "model: 'bedrock/amazon.titan-embed-text-v2:0', api_base: http://{}, {AWS}",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(router,r#"{"model":"emb","input":"hello","dimensions":2,"encoding_format":"base64","normalize":false,"extra_headers":{"x-call":"one"}}"#,StatusCode::OK).await;
    check_reply(&answer, (9, 0, 9));
    let sent = service.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1"
    );
    assert!(
        sent.head
            .contains("authorization: AWS4-HMAC-SHA256 Credential=route-access/")
    );
    assert!(sent.head.contains("/eu-west-1/bedrock/aws4_request"));
    assert!(sent.head.contains("x-call: one"));
    check_body(
        &sent.body,
        r#"{"inputText":"hello","dimensions":2,"embeddingTypes":["binary"],"normalize":false}"#,
    );
}

#[tokio::test]
async fn bedrock_multimodal_maps_the_embedding_length() {
    let body = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":3}"#;
    let service = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let params = format!(
        "model: bedrock/amazon.titan-embed-image-v1, api_base: http://{}, api_key: key",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(
        router,
        r#"{"model":"emb","input":"hello","dimensions":2}"#,
        StatusCode::OK,
    )
    .await;
    check_reply(&answer, (3, 0, 3));
    let sent = service.finish().unwrap();
    check_body(
        &sent.body,
        r#"{"inputText":"hello","embeddingConfig":{"outputEmbeddingLength":2}}"#,
    );
}

#[tokio::test]
async fn bedrock_cohere_keeps_batch_and_bearer() {
    let body = r#"{"embeddings":[[0.25,0.5],[1,2]],"meta":{"billed_units":{"input_tokens":5}}}"#;
    let service = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let params = format!(
        "model: bedrock/cohere.embed-english-v3, api_base: http://{}, api_key: bedrock-key",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(
        router,
        r#"{"model":"emb","input":["one","two"],"input_type":"search_query","dimensions":2}"#,
        StatusCode::OK,
    )
    .await;
    let sent = service.finish().unwrap();
    assert!(sent.head.contains("authorization: Bearer bedrock-key"));
    check_body(
        &sent.body,
        r#"{"texts":["one","two"],"input_type":"search_query","output_dimension":2}"#,
    );
    let result: MockEmbeddingReply = serde_json::from_slice(&answer).unwrap();
    assert_eq!(result.data[0].embedding, [0.25_f64, 0.5_f64]);
    assert_eq!(result.data[1].index, 1);
    assert_eq!(result.data[1].embedding, [1.0_f64, 2.0_f64]);
    assert_eq!(result.usage.prompt, 5);
    assert_eq!(result.usage.total, 5);
}

#[rstest]
#[case::deployment(", api_key: own", "huggingface_key: hub", "environment", "own")]
#[case::provider("", "huggingface_key: hub", "environment", "hub")]
#[case::environment("", "api_key: global", "environment", "environment")]
#[case::global("", "api_key: global", "", "global")]
#[tokio::test]
async fn huggingface_key_headers_options_and_usage(
    #[case] explicit: &str,
    #[case] settings: &str,
    #[case] key: &str,
    #[case] expected: &str,
) {
    let service = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let params = format!(
        "model: huggingface/org/embed, api_base: http://{}/hub{explicit}",
        service.address
    );
    let environment = BTreeMap::from([("HUGGINGFACE_API_KEY".to_owned(), key.to_owned())]);
    let router = gateway(&params, settings, environment, None);
    check_reply(&post(router, HUB, StatusCode::OK).await, (3, 3, 3));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /hub HTTP/1.1");
    assert!(
        sent.head
            .contains(&format!("authorization: Bearer {expected}"))
    );
    assert!(sent.head.contains("x-call: one"));
    assert!(sent.head.contains("x-replaced: two"));
    check_body(
        &sent.body,
        r#"{"inputs":{"query":"hello there","texts":["world"]},"options":{"wait_for_model":true}}"#,
    );
}

// SageMaker derives its TLS host from the signing region. Only the selected deployment resolves it locally.
async fn sagemaker_request(listener: TcpListener, response: Vec<u8>) -> (String, String) {
    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new(vec![SAGEMAKER.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    let tls = TlsAcceptor::from(Arc::new(server));
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = tls.accept(socket).await.unwrap();
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.unwrap());
    }
    let headers = String::from_utf8(bytes).unwrap();
    let size = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut body = vec![0_u8; size];
    stream.read_exact(&mut body).await.unwrap();
    stream.write_all(&response).await.unwrap();
    stream.shutdown().await.unwrap();
    (headers, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn sagemaker_signs_selected_endpoint_and_preserves_input() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let params = format!("model: sagemaker/hf-endpoint, {AWS}");
    let router = gateway(
        &params,
        "",
        BTreeMap::new(),
        Some(listener.local_addr().unwrap()),
    );
    let response = reply("200 OK", &[], "[[0.25,0.5]]");
    let upstream = timeout(
        Duration::from_secs(10),
        sagemaker_request(listener, response),
    );
    let call = post(
        router,
        r#"{"model":"emb","input":["two words"],"normalize":true}"#,
        StatusCode::OK,
    );
    let (received, answer) = join(upstream, call).await;
    check_reply(&answer, (2, 0, 2));
    let (head, body) = received.unwrap();
    assert!(head.starts_with("POST /endpoints/hf-endpoint/invocations HTTP/1.1"));
    assert!(head.contains("authorization: AWS4-HMAC-SHA256 Credential=route-access/"));
    assert!(head.contains("/eu-west-1/sagemaker/aws4_request"));
    check_body(&body, r#"{"inputs":["two words"],"normalize":true}"#);
}

#[rstest]
#[case::hub("huggingface/org/model", HUB)]
#[case::bedrock("bedrock/amazon.titan-embed-text-v1", TEXT)]
#[case::foundry("azure_ai/embed", TEXT)]
#[tokio::test]
async fn provider_refusal_keeps_status(#[case] model: &str, #[case] body: &'static str) {
    let service = serve(reply("429 Too Many Requests", &[], "{}"), Duration::ZERO).unwrap();
    let params = format!(
        "model: {model}, api_base: http://{}, api_key: key",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(router, body, StatusCode::TOO_MANY_REQUESTS).await;
    let result: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(result.error.error_type, "throttling_error");
    assert_eq!(result.error.code, "429");
    assert_eq!(result.error.param, None);
    assert!(service.finish().unwrap().line.starts_with("POST "));
}

#[tokio::test]
async fn sagemaker_refusal_keeps_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let params = format!("model: sagemaker/hf-endpoint, {AWS}");
    let router = gateway(
        &params,
        "",
        BTreeMap::new(),
        Some(listener.local_addr().unwrap()),
    );
    let response = reply("403 Forbidden", &[], r#"{"message":"refused"}"#);
    let upstream = timeout(
        Duration::from_secs(10),
        sagemaker_request(listener, response),
    );
    let (received, _) = join(upstream, post(router, TEXT, StatusCode::FORBIDDEN)).await;
    assert!(
        received
            .unwrap()
            .0
            .starts_with("POST /endpoints/hf-endpoint/invocations ")
    );
}

#[rstest]
#[case::tokens(r#"{"model":"emb","input":[1,2]}"#)]
#[case::token_lists(r#"{"model":"emb","input":[[1,2]]}"#)]
#[case::headers(r#"{"model":"emb","input":"hello","headers":{"x-key":42}}"#)]
#[tokio::test]
async fn invalid_text_or_headers_stop_before_dispatch(#[case] body: &'static str) {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let params = format!(
        "model: azure_ai/embed, api_base: http://{}, api_key: key",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(router, body, StatusCode::BAD_REQUEST).await;
    let result: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert!(!result.error.message.is_empty());
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn configured_mock_bypasses_bedrock() {
    let service = serve(reply("429 Too Many Requests", &[], "{}"), Duration::ZERO).unwrap();
    let params = format!(
        "model: bedrock/amazon.titan-embed-text-v1, api_base: http://{}, api_key: key, mock_response: [0.25,0.5]",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    check_reply(&post(router, TEXT, StatusCode::OK).await, (10, 0, 0));
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn bedrock_without_an_installed_runtime_is_unavailable() {
    let source = "model_list:\n  - {model_name: emb, litellm_params: {model: bedrock/amazon.titan-embed-text-v1}}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let (executor, _) = executor_and_shared(&config, BTreeMap::new(), None);
    let request = EmbeddingRequest::parse(TEXT.as_bytes()).unwrap();
    let result = provider_embedding(
        &executor,
        &executor.deployments[0],
        &request,
        &azure_composition(),
        None,
    )
    .await;
    assert!(
        matches!(result,Err(CallError::Route(EmbeddingError::UnsupportedProvider{model})) if model=="bedrock/amazon.titan-embed-text-v1")
    );
}

#[tokio::test]
async fn foundry_malformed_body_does_not_expose_the_upstream_text() {
    let service = serve(reply("200 OK", &[], "private data"), Duration::ZERO).unwrap();
    let params = format!(
        "model: azure_ai/embed, api_base: http://{}, api_key: key",
        service.address
    );
    let router = gateway(&params, "", BTreeMap::new(), None);
    let answer = post(router, TEXT, StatusCode::INTERNAL_SERVER_ERROR).await;
    let result: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert!(
        result
            .error
            .message
            .contains("the embedding adapter failed")
    );
    assert!(!result.error.message.contains("private data"));
    assert!(service.finish().unwrap().line.starts_with("POST "));
}
