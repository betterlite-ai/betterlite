use std::{collections::BTreeMap, net::SocketAddr, ptr, sync::Arc, time::Duration};

use crate::proxy_router::tests::router_over;
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sso::boot_environment;
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::chat::deployment::Provider;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::future::join;
use rand::{SeedableRng as _, rngs::StdRng};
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

use super::{ErrorEnvelope, MockEmbeddingReply, embedding_routes, exchange, post};
use crate::routes::tests::executor_and_shared;
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const THROTTLED: StatusCode = StatusCode::TOO_MANY_REQUESTS;
const DEADLINE: StatusCode = StatusCode::REQUEST_TIMEOUT;
const FAILED: &str = "500 Internal Server Error";
const INVALID: &str = "invalid_request_error";
pub(super) const SAGEMAKER: &str = "runtime.sagemaker.eu-west-1.amazonaws.com";
pub(super) const AWS: &str = "aws_region_name: eu-west-1, aws_access_key_id: route-access, aws_secret_access_key: route-secret";
const FEATURE: &str = r#"{"model":"emb","input":"hello","input_type":"feature-extraction"}"#;
pub(super) const VECTOR: &str = "[[0.25,0.5]]";
const KEY: &str = "HUGGINGFACE_API_KEY";
const TITAN: &str = "bedrock/amazon.titan-embed-text-v2:0";
const TITAN_V1: &str = "bedrock/amazon.titan-embed-text-v1";
const COHERE: &str = "bedrock/cohere.embed-english-v3";
const REGION_KEY: &str = "aws_region_name: eu-west-1, api_key: own";
pub(super) const TEXT: &str = r#"{"model":"emb","input":"hello"}"#;
const HUB: &str = r#"{"model":"emb","input":["hello there","world"],"input_type":"rerank","wait_for_model":true,"headers":{"x-call":"one","x-replaced":"old"},"extra_headers":{"x-replaced":"two"}}"#;
pub(super) const FOUNDRY: &str = r#"{"data":[{"index":0,"object":"embedding","embedding":[0.25,0.5]}],"usage":{"prompt_tokens":4,"total_tokens":4}}"#;

fn gateway(
    params: &str,
    settings: &str,
    environment: BTreeMap<String, String>,
    resolve: Option<SocketAddr>,
) -> Router {
    let source = format!(
        "model_list:\n - model_name: other\n   litellm_params: {{model: openai/other}}\n - model_name: emb\n   litellm_params: {{{params}}}\nlitellm_settings: {{{settings}}}\n"
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let (mut executor, mut shared) = executor_and_shared(&config, environment.clone(), None);
    shared.live_secrets.environment = Arc::new(Mutex::new(environment));
    if let Some(address) = resolve {
        executor.client.client = base_builder()
            .no_proxy()
            .tls_danger_accept_invalid_certs(true)
            .resolve(SAGEMAKER, address)
            .build()
            .unwrap();
    }
    routes(Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    )))
}
fn endpoint(address: SocketAddr, model: &str, params: &str) -> Router {
    let row = format!("model: '{model}', api_base: http://{address}, {params}");
    gateway(&row, "", BTreeMap::new(), None)
}

pub(super) fn routes(state: Arc<ServerState>) -> Router {
    let chat = Arc::clone(&state.executor);
    embedding_routes(chat, None, None, state.embedding_runtimes()).layer(Extension(state))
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

pub(super) fn check_body(received: &str, expected: &str) {
    let actual: Object = serde_json::from_str(received).unwrap();
    let wanted: Object = serde_json::from_str(expected).unwrap();
    assert_eq!(actual, wanted);
}
#[tokio::test]
async fn foundry_text_uses_deployment_and_projects_token_header() {
    let upstream = [
        ("num_tokens", "7"),
        ("x-ratelimit-remaining-tokens", "37"),
        ("x-ratelimit-reset-tokens", "10"),
        ("llm_provider-x-trace", "a"),
    ];
    let service = serve(reply("200 OK", &upstream, FOUNDRY), Duration::ZERO).unwrap();
    let params = format!(
        "model: azure_ai/org/embed, api_key: own, api_base: http://{}/v1",
        service.address
    );
    let settings = "api_key: other, api_base: http://127.0.0.1:1";
    let router = gateway(&params, settings, BTreeMap::new(), None);
    let request = r#"{"model":"emb","input":"hello","dimensions":2,"input_type":"query","user":null,"custom":null,"_litellm_private":"ignored","aws_access_key_id":"ignored","api_key":"ignored","azure_ad_token":"ignored"}"#;
    let (headers, answer) = exchange(router, request, StatusCode::OK).await;
    check_reply(&answer, (7, 0, 4));
    check_projected(&headers);
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer own"));
    check_body(
        &sent.body,
        r#"{"model":"org/embed","input":"hello","dimensions":2,"input_type":"query"}"#,
    );
}

fn check_projected(headers: &HeaderMap) {
    assert!(!headers.contains_key("x-ratelimit-reset-tokens"));
    assert_eq!(headers["llm_provider-x-ratelimit-reset-tokens"], "10");
    assert_eq!(headers["llm_provider-x-trace"], "a");
    assert!(!headers.contains_key("llm_provider-llm_provider-x-trace"));
    assert_eq!(headers["llm_provider-num_tokens"], "7");
    assert_eq!(headers["x-ratelimit-remaining-tokens"], "37");
    let remaining = "llm_provider-x-ratelimit-remaining-tokens";
    assert_eq!(headers.get_all(remaining).iter().count(), 1);
    assert_eq!(headers[remaining], "37");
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
    let params = "model: azure_ai/embed, azure_ad_token: ignored";
    let router = gateway(params, "", environment, None);
    let request = r#"{"model":"emb","input":["data:image/png;base64,aGVsbG8="],"truncate":"END"}"#;
    let answer = post(router, request, StatusCode::OK).await;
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
#[case::global(", api_key: global", ", azure_ad_token: supplied", "global")]
#[case::entra("", "", "entra")]
#[case::deployment("", ", api_key: own", "own")]
#[case::empty(", api_key: ''", ", api_key: '', azure_ad_token: supplied", "supplied")]
#[tokio::test]
async fn foundry_global_base_and_key_fallback(
    #[case] key: &str,
    #[case] auth: &str,
    #[case] expected: &str,
) {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let settings = format!("api_base: http://{}/v1{key}", service.address);
    let environment = BTreeMap::from([
        ("AZURE_AI_API_KEY".to_owned(), String::new()),
        ("AZURE_AD_TOKEN".to_owned(), "entra".to_owned()),
    ]);
    let params = format!("model: azure_ai/embed{auth}");
    let router = gateway(&params, &settings, environment, None);
    check_reply(&post(router, TEXT, StatusCode::OK).await, (4, 0, 4));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    let expected_auth = format!("authorization: Bearer {expected}");
    assert!(sent.head.contains(&expected_auth));
}

pub(super) fn paired(params: [&str; 2], ids: [&str; 2]) -> ServerState {
    let rows = params
        .into_iter()
        .zip(ids)
        .map(|(row, info)| {
            format!(" - model_name: emb\n   model_info: {{{info}}}\n   litellm_params: {{{row}}}")
        })
        .collect::<Vec<_>>();
    let list = rows.join("\n");
    let source =
        format!("router_settings: {{ignore_invalid_deployments: true}}\nmodel_list:\n{list}");
    let config = super::config_for(&source);
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let entries = serde_saphyr::from_str(&list).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    ServerState::new(&config, Arc::new(chat), Arc::new(shared))
}
fn select_row(state: &ServerState, index: usize) -> String {
    let executor = &state.executor;
    let row = &executor.deployments[index];
    // Replay the seeded draw that selects this row without changing its credentials or weight.
    let seed = (0_u64..100)
        .find(|candidate| {
            *executor.random.lock().unwrap() = StdRng::seed_from_u64(*candidate);
            ptr::addr_eq(pick_deployment(executor, "emb").unwrap(), row)
        })
        .unwrap();
    *executor.random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    catalog.models[index].id().unwrap().to_owned()
}

async fn call_pair(server: ServerState, body: &str, tokens: (u64, u64, u64)) {
    let state = Arc::new(server);
    let router = routes(Arc::clone(&state));
    let ask = async |index| {
        let id = select_row(&state, index);
        let (headers, answer) = exchange(router.clone(), body, StatusCode::OK).await;
        check_reply(&answer, tokens);
        assert_eq!(headers["x-litellm-model-id"], id.as_str());
    };
    ask(0).await;
    ask(1).await;
}
#[tokio::test]
async fn identical_hub_rows_follow_live_key_rotation() {
    let service = serve_each(vec![reply("200 OK", &[], VECTOR); 2]).unwrap();
    let address = service.address;
    let params = format!("model: huggingface/org/embed, api_base: http://{address}");
    let state = Arc::new(paired([params.as_str(); 2], [""; 2]));
    let live = &state.shared.live_secrets.environment;
    let router = routes(Arc::clone(&state));
    let ask = async |index, key: &str| {
        select_row(&state, index);
        live.lock().await.insert(KEY.to_owned(), key.to_owned());
        let answer = post(router.clone(), FEATURE, StatusCode::OK).await;
        check_reply(&answer, (5, 5, 5));
    };
    ask(0, "first").await;
    ask(1, "second").await;
    let requests = service.finish().unwrap();
    assert!(requests[0].head.contains("authorization: Bearer first"));
    assert!(requests[1].head.contains("authorization: Bearer second"));
}
#[rstest]
#[case::strict(0, StatusCode::INTERNAL_SERVER_ERROR, [""; 2])]
#[case::collision(0, StatusCode::INTERNAL_SERVER_ERROR, ["", r#"id: "\0embedding:true""#])]
#[case::same_id_strict(0, StatusCode::INTERNAL_SERVER_ERROR, ["id: shared"; 2])]
#[case::same_id_relaxed(1, StatusCode::OK, ["id: shared"; 2])]
#[case::relaxed(1, StatusCode::OK, [""; 2])]
#[tokio::test]
async fn hub_tls_policy_belongs_to_the_selected_row(
    #[case] index: usize,
    #[case] status: StatusCode,
    #[case] ids: [&str; 2],
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let rows = [true, false].map(|tls| format!(
        "model: huggingface/org/embed, api_key: own, api_base: https://{address}, ssl_verify: {tls}"
    ));
    let state = Arc::new(paired(rows.each_ref().map(String::as_str), ids));
    select_row(&state, index);
    let router = routes(Arc::clone(&state));
    let upstream = tls_embedding(listener, index == 0, VECTOR);
    let both = join(upstream, post(router, FEATURE, status));
    timeout(Duration::from_secs(10), both).await.unwrap();
}

async fn tls_embedding(listener: TcpListener, verify: bool, body: &str) {
    if verify {
        let (socket, _) = listener.accept().await.unwrap();
        acceptor().accept(socket).await.unwrap_err();
    } else {
        let sent = sagemaker_request(listener, reply("200 OK", &[], body)).await;
        assert!(sent.0.contains("authorization: Bearer own"));
    }
}

#[rstest]
#[case::strict(true, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::relaxed(false, StatusCode::OK)]
#[tokio::test]
async fn gigachat_uses_catalog_tls_without_an_explicit_id(
    #[case] verify: bool,
    #[case] status: StatusCode,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let rows = format!(
        "- model_name: emb\n  litellm_params: {{model: gigachat/EmbeddingsGigaR, api_base: https://{address}, ssl_verify: {verify}}}"
    );
    let settings = format!("litellm_settings: {{ssl_verify: {}}}", !verify);
    let config = super::config_for(&format!("{settings}\nmodel_list:\n{rows}"));
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let environment = &shared.live_secrets.environment;
    environment
        .lock()
        .await
        .insert("GIGACHAT_ACCESS_TOKEN".to_owned(), "own".to_owned());
    let entries = serde_saphyr::from_str(&rows).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    let upstream = tls_embedding(listener, verify, super::EMBEDDING_ANSWER);
    let call = post(routes(state), TEXT, status);
    timeout(Duration::from_secs(10), join(upstream, call))
        .await
        .unwrap();
}

#[tokio::test]
async fn catalog_embedding_initializes_a_new_tls_policy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let configured = format!(
        "- {{model_name: emb, litellm_params: {{model: huggingface/org/embed, api_key: own, api_base: https://{address}}}}}"
    );
    let live = configured.replace("api_key: own", "api_key: own, ssl_verify: false");
    let router = routes(super::installed(&configured, &live));
    let upstream = sagemaker_request(listener, reply("200 OK", &[], VECTOR));
    let calls = join(upstream, post(router, FEATURE, StatusCode::OK));
    let ((head, _body), answer) = timeout(Duration::from_secs(10), calls).await.unwrap();
    assert!(head.contains("authorization: Bearer own"));
    check_reply(&answer, (5, 5, 5));
}

#[tokio::test]
async fn inferred_titan_rows_sign_with_the_selected_credentials() {
    let body = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
    let service = serve_each(vec![reply("200 OK", &[], body); 2]).unwrap();
    let params = ["first", "second"].map(|access| format!(
        "model: amazon.titan-embed-text-v1, aws_region_name: eu-west-1, aws_access_key_id: {access}, aws_secret_access_key: secret, api_base: http://{}",
        service.address
    ));
    let state = paired(params.each_ref().map(String::as_str), [""; 2]);
    state.executor.model_cost.store(Arc::default());
    call_pair(state, TEXT, (1, 0, 1)).await;
    let requests = service.finish().unwrap();
    assert!(requests[0].head.contains("Credential=first/"));
    assert!(requests[1].head.contains("Credential=second/"));
}
#[tokio::test]
async fn hub_rows_use_the_selected_request_defaults() {
    let service = serve_each(vec![reply("200 OK", &[], VECTOR); 2]).unwrap();
    let params = ["0.2", "0.7"].map(|value| {
        format!(
            "model: huggingface/org/embed, api_key: own, top_p: {value}, api_base: http://{}",
            service.address
        )
    });
    let state = paired(params.each_ref().map(String::as_str), [""; 2]);
    call_pair(state, FEATURE, (5, 5, 5)).await;
    let requests = service.finish().unwrap();
    check_body(
        &requests[0].body,
        r#"{"inputs":"hello","parameters":{"top_p":0.2}}"#,
    );
    check_body(
        &requests[1].body,
        r#"{"inputs":"hello","parameters":{"top_p":0.7}}"#,
    );
}

fn check_foundry_request(sent: &CapturedRequest, token: &str) {
    let authorization = sent
        .head
        .lines()
        .filter_map(|line| line.strip_prefix("authorization: "));
    let values = authorization.collect::<Vec<_>>();
    assert_eq!(values, [format!("Bearer {token}")]);
    check_body(&sent.body, r#"{"model":"embed","input":["hello"]}"#);
}
#[tokio::test]
async fn foundry_uses_only_the_selected_deployments_entra_token() {
    let service = serve_each(vec![reply("200 OK", &[], FOUNDRY); 2]).unwrap();
    let params = ["first", "second"].map(|token| {
        format!(
            "model: azure_ai/embed, api_base: http://{}, azure_ad_token: {token}",
            service.address
        )
    });
    let state = paired(params.each_ref().map(String::as_str), [""; 2]);
    let rows = &state.executor.deployments;
    assert!(rows.iter().all(|row| row.api_key.is_none()));
    call_pair(state, r#"{"model":"emb","input":["hello"]}"#, (4, 0, 4)).await;
    let requests = service.finish().unwrap();
    assert_eq!(requests.len(), 2);
    check_foundry_request(&requests[0], "first");
    check_foundry_request(&requests[1], "second");
}
#[rstest]
#[case::credentials("aws_access_key_id: first", "aws_access_key_id: second")]
#[case::region("aws_region_name: us-east-1", "aws_region_name: eu-west-1")]
fn sagemaker_rows_keep_distinct_catalog_ids(#[case] first: &str, #[case] second: &str) {
    let params = [first, second].map(|field| format!("model: sagemaker/endpoint, {field}"));
    let state = paired(params.each_ref().map(String::as_str), [""; 2]);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let rows = [0, 1].map(|index: usize| super::resolve(&state, &catalog.models[index]).unwrap().0);
    assert_ne!(rows[0].model_id, rows[1].model_id);
    assert_eq!(rows[0].model_id, catalog.models[0].id().unwrap());
    assert_eq!(rows[1].model_id, catalog.models[1].id().unwrap());
}
#[tokio::test]
async fn bedrock_signs_titan_single_text_and_maps_options() {
    let body = r#"{"embeddingsByType":{"binary":[0.25,0.5]},"inputTextTokenCount":9}"#;
    let service = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let router = endpoint(service.address, TITAN, AWS);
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
    let model = "bedrock/amazon.titan-embed-image-v1";
    let router = endpoint(service.address, model, REGION_KEY);
    let request = r#"{"model":"emb","input":"hello","dimensions":2}"#;
    let answer = post(router, request, StatusCode::OK).await;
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
    let bearer = "aws_region_name: eu-west-1, api_key: bedrock-key";
    let router = endpoint(service.address, COHERE, bearer);
    let request =
        r#"{"model":"emb","input":["one","two"],"input_type":"search_query","dimensions":2}"#;
    let answer = post(router, request, StatusCode::OK).await;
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

#[test]
fn hub_embedding_key_does_not_replace_the_chat_key() {
    let config = super::config_for(
        "model_list:\n - model_name: emb\n   litellm_params: {model: huggingface/org/embed}\nlitellm_settings: {huggingface_key: hub}\n",
    );
    let (executor, _) = executor_and_shared(&config, BTreeMap::new(), None);
    assert!(executor.deployments[0].api_key.is_none());
}
#[rstest]
#[case::deployment(", api_key: own", "huggingface_key: hub", "environment", "own")]
#[case::provider("", "huggingface_key: hub", "environment", "hub")]
#[case::environment("", "api_key: global", "environment", "environment")]
#[case::global("", "api_key: global", "", "global")]
#[case::empty_call(", api_key: ''", "huggingface_key: hub", "environment", "hub")]
#[case::empty_setting("", "huggingface_key: ''", "environment", "environment")]
#[tokio::test]
async fn huggingface_key_headers_options_and_usage(
    #[case] explicit: &str,
    #[case] settings: &str,
    #[case] key: &str,
    #[case] expected: &str,
) {
    let service = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let params = format!("model: huggingface/org/embed{explicit}");
    let base = format!("http://{}/hub", service.address);
    let environment = BTreeMap::from([
        (KEY.to_owned(), key.to_owned()),
        ("HF_API_BASE".to_owned(), base),
    ]);
    let router = gateway(&params, settings, environment, None);
    check_reply(&post(router, HUB, StatusCode::OK).await, (3, 3, 3));
    let sent = service.finish().unwrap();
    assert_eq!(sent.line, "POST /hub HTTP/1.1");
    let expected_auth = format!("authorization: Bearer {expected}");
    assert!(sent.head.contains(&expected_auth));
    assert!(sent.head.contains("x-call: one"));
    assert!(sent.head.contains("x-replaced: two"));
    check_body(
        &sent.body,
        r#"{"inputs":{"query":"hello there","texts":["world"]},"options":{"wait_for_model":true}}"#,
    );
}

fn acceptor() -> TlsAcceptor {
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
    TlsAcceptor::from(Arc::new(server))
}
pub(super) async fn sagemaker_request(listener: TcpListener, answer: Vec<u8>) -> (String, String) {
    let tls = acceptor();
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
        .map_or(0, |length| length.parse::<usize>().unwrap());
    let mut body = vec![0_u8; size];
    stream.read_exact(&mut body).await.unwrap();
    stream.write_all(&answer).await.unwrap();
    stream.shutdown().await.unwrap();
    (headers, String::from_utf8(body).unwrap())
}

async fn sagemaker_gateway() -> (TcpListener, Router) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let params = format!("model: sagemaker/hf-endpoint, {AWS}, api_base: https://{SAGEMAKER}");
    let address = listener.local_addr().unwrap();
    let router = gateway(&params, "", BTreeMap::new(), Some(address));
    (listener, router)
}
#[tokio::test]
async fn sagemaker_signs_selected_endpoint_and_preserves_input() {
    let (listener, router) = sagemaker_gateway().await;
    let response = reply("200 OK", &[], VECTOR);
    let serve = sagemaker_request(listener, response);
    let upstream = timeout(Duration::from_secs(10), serve);
    let request = r#"{"model":"emb","input":["two words"],"normalize":true}"#;
    let call = post(router, request, StatusCode::OK);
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
#[case::bedrock(TITAN_V1, TEXT)]
#[case::foundry("azure_ai/embed", TEXT)]
#[tokio::test]
async fn provider_refusal_keeps_status(#[case] model: &str, #[case] body: &'static str) {
    let response = reply("429 Too Many Requests", &[("Retry-After", "7")], "{}");
    let service = serve(response, Duration::ZERO).unwrap();
    let router = endpoint(service.address, model, "api_key: key");
    let (headers, answer) = exchange(router, body, StatusCode::TOO_MANY_REQUESTS).await;
    if model.starts_with("azure_ai/") {
        assert_eq!(headers["llm_provider-retry-after"], "7");
    }
    assert_failure(&answer, "429", "throttling_error");
    assert!(service.finish().unwrap().line.starts_with("POST "));
}
#[rstest]
#[case::denied("private", "403 Forbidden", StatusCode::FORBIDDEN, "permission_error")]
#[case::unavailable("private", FAILED, UNAVAILABLE, "internal_server_error")]
#[case::timeout("Request timed out", FAILED, DEADLINE, INVALID)]
#[tokio::test]
async fn sagemaker_refusal_keeps_status(
    #[case] message: &str,
    #[case] status: &str,
    #[case] expected: StatusCode,
    #[case] kind: &str,
) {
    let (listener, router) = sagemaker_gateway().await;
    let response = reply(status, &[], &format!(r#"{{"message":"{message}"}}"#));
    let serve = sagemaker_request(listener, response);
    let upstream = timeout(Duration::from_secs(10), serve);
    let (received, answer) = join(upstream, post(router, TEXT, expected)).await;
    assert_failure(&answer, expected.as_str(), kind);
    let (head, _) = received.unwrap();
    assert!(head.starts_with("POST /endpoints/hf-endpoint/invocations "));
}
#[rstest]
#[case::tokens(r#"{"model":"emb","input":[1,2]}"#)]
#[case::token_lists(r#"{"model":"emb","input":[[1,2]]}"#)]
#[case::headers(r#"{"model":"emb","input":"hello","headers":{"x-key":42}}"#)]
#[tokio::test]
async fn invalid_text_or_headers_stop_before_dispatch(#[case] body: &'static str) {
    let service = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let router = endpoint(service.address, "azure_ai/embed", "api_key: key");
    let answer = post(router, body, StatusCode::BAD_REQUEST).await;
    let result: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert!(!result.error.message.is_empty());
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}
#[rstest]
#[case::configured(", mock_response: [9]")]
#[case::live("")]
#[tokio::test]
async fn authorized_client_mock_wins(#[case] operator: &str) {
    let service = serve(
        reply("500 Internal Server Error", &[], "{}"),
        Duration::ZERO,
    )
    .unwrap();
    let router = endpoint(
        service.address,
        TITAN_V1,
        &format!("{REGION_KEY}{operator}"),
    );
    let key =
        super::caller_through_key_stage(r#"{"metadata":{"allow_client_mock_response":true}}"#);
    let body = r#"{"model":"emb","input":"hello","mock_response":[0.25,0.5]}"#;
    let answer = post(router.layer(Extension(key)), body, StatusCode::OK).await;
    check_reply(&answer, (10, 0, 0));
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}
#[tokio::test]
async fn shared_id_keeps_live_and_mock_rows_separate() {
    let service = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let live = format!(
        "model: huggingface/org/embed, api_key: own, api_base: http://{}",
        service.address
    );
    let mock = format!("{live}, mock_response: [0.25,0.5]");
    let state = Arc::new(paired([&live, &mock], ["id: shared"; 2]));
    let router = routes(Arc::clone(&state));
    select_row(&state, 1);
    let mocked = post(router.clone(), FEATURE, StatusCode::OK).await;
    check_reply(&mocked, (10, 0, 0));
    select_row(&state, 0);
    check_reply(&post(router, FEATURE, StatusCode::OK).await, (5, 5, 5));
    assert!(service.finish().unwrap().line.starts_with("POST "));
}

pub(super) async fn managed_key() -> String {
    let reader = Arc::new(RecordingReader::default());
    let entry = ("EMBED_KEY".to_owned(), "managed".to_owned());
    *reader.answers.lock().unwrap() = BTreeMap::from([entry]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let value = secrets.secret_if_text("os.environ/EMBED_KEY").await;
    value.unwrap().unwrap()
}
async fn catalog_call(params: &str, body: &str, managed: bool) -> (HeaderMap, Vec<u8>) {
    let raw = format!("model_name: emb\n   litellm_params: {{{params}}}");
    let vars = [("EMBED_KEY", "own"), ("STORE", "true"), ("STOP", "set")];
    let lookup = BTreeMap::from(vars.map(|(key, value)| (key.to_owned(), value.to_owned())));
    // The catalog omits the first group even though it shares the Bedrock backend.
    let skipped = format!("model_name: other\n   litellm_params: {{model: {TITAN_V1}}}");
    let openai = "{model_name: extra, litellm_params: {model: openai/other}}";
    let source = format!(
        "model_list:\n - {skipped}\n - {raw}\n - {openai}\nenvironment_variables: {{EMBED_KEY: changed}}"
    );
    let key = if managed {
        managed_key().await
    } else {
        lookup["EMBED_KEY"].clone()
    };
    let resolved = raw
        .replace("\n   ", "\n")
        .replace("os.environ/EMBED_KEY", &key)
        .replace("os.environ/STORE", "true");
    let row: ModelEntry = serde_saphyr::from_str(&resolved).unwrap();
    let loader = ConfigLoader { lookup };
    let config = loader.load(&source).unwrap();
    let environment = boot_environment(&config, loader.lookup);
    assert_eq!(environment["EMBED_KEY"], "changed");
    let (chat, shared) = executor_and_shared(&config, environment, None);
    let entries = vec![row, serde_saphyr::from_str(openai).unwrap()];
    assert!(shared.router.install(router_over(&config, entries)));
    let catalog = shared.router.get().unwrap().catalog_snapshot();
    let id = catalog.models[0].id().unwrap();
    let state = ServerState::new(&config, Arc::new(chat), Arc::new(shared));
    let answer = exchange(routes(Arc::new(state)), body, StatusCode::OK).await;
    assert_eq!(answer.0["x-litellm-model-id"], id);
    answer
}
#[rstest]
#[case::overlay(false)]
#[case::secret_manager(true)]
#[tokio::test]
async fn configured_mock_bypasses_bedrock(#[case] managed: bool) {
    let service = serve(reply("429 Too Many Requests", &[], "{}"), Duration::ZERO).unwrap();
    let params = format!(
        "model: bedrock/amazon.titan-embed-text-v1, api_base: http://{}, aws_region_name: eu-west-1, api_key: os.environ/EMBED_KEY, store: os.environ/STORE, stop: [os.environ/STOP], mock_response: [0.25,0.5]",
        service.address
    );
    let (_, answer) = catalog_call(&params, TEXT, managed).await;
    check_reply(&answer, (10, 0, 0));
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}
#[tokio::test]
async fn bedrock_without_an_installed_runtime_is_unavailable() {
    let params = ["us-east-1", "eu-west-1"]
        .map(|region| format!("model: {TITAN_V1}, aws_region_name: {region}"));
    let mut state = paired(params.each_ref().map(String::as_str), [""; 2]);
    let runtime = state.anthropic_runtime.runtime.as_mut().unwrap();
    Arc::get_mut(runtime).unwrap().bedrock = None;
    let router = routes(Arc::new(state));
    let body = post(router, TEXT, StatusCode::NOT_IMPLEMENTED).await;
    assert_failure(&body, "501", "internal_server_error");
    let parsed: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert!(parsed.error.message.contains(TITAN_V1));
}
#[rstest]
#[case::live(false)]
#[case::network_mock(true)]
#[tokio::test]
async fn foundry_malformed_body_does_not_expose_the_upstream_text(#[case] mocked: bool) {
    let service = serve(reply("200 OK", &[], "private data"), Duration::ZERO).unwrap();
    let settings = format!("network_mock: {mocked}");
    let base = service.address;
    let params =
        format!("model: azure_ai/embed, api_key: own, ssl_verify: true, api_base: http://{base}");
    let router = gateway(&params, &settings, BTreeMap::new(), None);
    let answer = post(router, TEXT, StatusCode::INTERNAL_SERVER_ERROR).await;
    let result: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    let message = result.error.message;
    assert!(message.contains("the embedding adapter failed"));
    assert!(!message.contains("private data"));
    if mocked {
        assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert!(service.finish().unwrap().line.starts_with("POST "));
    }
}
#[rstest]
#[case::scalar(5, FEATURE, r#"{"inputs":"hello","parameters":{"top_p":0.2}}"#)]
#[case::list(
    1,
    r#"{"model":"emb","input":["hello"],"top_p":0.3,"input_type":"feature-extraction"}"#,
    r#"{"inputs":["hello"],"parameters":{"top_p":0.3}}"#
)]
#[case::tokens(
    1,
    r#"{"model":"emb","input":[[15339]],"input_type":"feature-extraction"}"#,
    r#"{"inputs":["hello"],"parameters":{"top_p":0.2}}"#
)]
#[tokio::test]
async fn hub_preserves_input_defaults_and_private_query(
    #[case] tokens: u64,
    #[case] input: &str,
    #[case] expected: &str,
) {
    let service = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let base = format!("http://{}/hub", service.address);
    let params = format!(
        "model: huggingface/org/embed, api_base: '{base}?version=1', top_p: 0.2, api_key: os.environ/EMBED_KEY"
    );
    let (headers, answer) = catalog_call(&params, input, false).await;
    assert_eq!(headers["x-litellm-model-api-base"], base);
    check_reply(&answer, (tokens, tokens, tokens));
    let sent = service.finish().unwrap();
    assert!(sent.head.contains("authorization: Bearer own"));
    assert_eq!(sent.line, "POST /hub?version=1 HTTP/1.1");
    check_body(&sent.body, expected);
}
#[rstest]
#[case::count(1025, 0, "headers")]
#[case::extra_count(1025, 0, "extra_headers")]
#[case::bytes(1, 0xF000, "headers")]
#[case::extra_bytes(1, 0xF000, "extra_headers")]
#[case::merged_count(1024, 0, "both")]
#[case::merged_size(1, 0xEFFE, "both")]
#[case::replaced_size(1, 0xF000, "replaced")]
#[tokio::test]
async fn oversized_headers_rejected_locally(
    #[case] count: usize,
    #[case] bytes: usize,
    #[case] key: &str,
) {
    let headers: BTreeMap<_, _> = (0..count)
        .map(|index| (format!("h{index}"), "a".repeat(bytes)))
        .collect();
    let map = serde_json::to_string(&headers).unwrap();
    let fields = if key == "replaced" {
        format!(r#""headers":{map},"extra_headers":{{"h0":"x"}}"#)
    } else if key == "both" {
        format!(r#""headers":{map},"extra_headers":{{"other":"extra"}}"#)
    } else {
        format!(r#""{key}":{map}"#)
    };
    let body =
        format!(r#"{{"model":"emb","input":["hello","world"],"input_type":"rerank",{fields}}}"#);
    let service = serve(reply("200 OK", &[], VECTOR), Duration::ZERO).unwrap();
    let router = endpoint(service.address, "huggingface/hub", "api_key: key");
    let answer = post(router, &body, StatusCode::BAD_REQUEST).await;
    assert_failure(&answer, "400", "invalid_request_error");
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}

fn assert_failure(body: &[u8], code: &str, kind: &str) {
    let parsed: ErrorEnvelope = serde_json::from_slice(body).unwrap();
    assert_eq!(parsed.error.error_type, kind);
    assert_eq!(parsed.error.param, None);
    assert_eq!(parsed.error.code, code);
    assert!(!parsed.error.message.contains("private"));
}
#[rstest]
#[case::throttled("Rate limit reached", THROTTLED, "throttling_error")]
#[case::timeout("Request timed out", DEADLINE, INVALID)]
#[tokio::test]
async fn hub_error_in_success_body(
    #[case] message: &str,
    #[case] status: StatusCode,
    #[case] kind: &str,
) {
    let error = format!(r#"{{"error":"{message}"}}"#);
    let service = serve(reply("200 OK", &[], &error), Duration::ZERO).unwrap();
    let router = endpoint(service.address, "huggingface/hub", "api_key: key");
    let answer = post(router, HUB, status).await;
    assert_failure(&answer, status.as_str(), kind);
    assert!(service.finish().unwrap().line.starts_with("POST "));
}
#[rstest]
#[case::inferred(
    "amazon.titan-embed-text-v1",
    r#"{"model":"emb","input":[[15339]]}"#,
    r#"{"inputText":"hello"}"#,
    r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#
)]
#[case::marengo("bedrock/twelvelabs.marengo-embed-2-7-v1:0",r#"{"model":"emb","input":"hello","encoding_format":"float"}"#,r#"{"inputType":"text","inputText":"hello","textTruncate":"end","embeddingOption":["visual-text","visual-image"]}"#,r#"{"data":[{"embedding":[0.25,0.5]}]}"#)]
#[tokio::test]
async fn bedrock_inference_and_parameters(
    #[case] model: &str,
    #[case] body: &str,
    #[case] expected: &str,
    #[case] result: &str,
) {
    let service = serve(reply("200 OK", &[], result), Duration::ZERO).unwrap();
    let router = endpoint(service.address, model, AWS);
    let answer = post(router, body, StatusCode::OK).await;
    let decoded: MockEmbeddingReply = serde_json::from_slice(&answer).unwrap();
    assert_eq!(decoded.data[0].embedding, [0.25_f64, 0.5_f64]);
    check_body(&service.finish().unwrap().body, expected);
}
#[rstest]
#[case::refusal(TITAN_V1, FAILED, 0, UNAVAILABLE, "internal_server_error")]
#[case::retry(TITAN_V1, "429 Too Many Requests", 0, THROTTLED, "throttling_error")]
#[case::timeout(TITAN_V1, "200 OK", 500, DEADLINE, INVALID)]
#[case::throttled(TITAN_V1, "400 Bad Request", 0, THROTTLED, "throttling_error")]
#[case::foundry_timeout("azure_ai/embed", "200 OK", 500, DEADLINE, INVALID)]
#[tokio::test]
async fn embedding_error_details(
    #[case] model: &str,
    #[case] status: &str,
    #[case] pause: u64,
    #[case] expected: StatusCode,
    #[case] kind: &str,
) {
    let message = if status == "400 Bad Request" {
        "ThrottlingException private"
    } else {
        "private"
    };
    let response = reply(status, &[("Retry-After", "7")], message);
    let service = serve(response, Duration::from_millis(pause)).unwrap();
    let params = format!("{REGION_KEY}, timeout: 0.2");
    let router = endpoint(service.address, model, &params);
    let (headers, answer) = exchange(router, TEXT, expected).await;
    assert_failure(&answer, expected.as_str(), kind);
    if expected == StatusCode::TOO_MANY_REQUESTS {
        assert_eq!(headers["llm_provider-retry-after"], "7");
    }
    assert!(service.finish().unwrap().line.starts_with("POST "));
}
#[rstest]
#[case::items(2049, 1)]
#[case::expanded(1024, 0x5000)]
#[tokio::test]
async fn bedrock_batch_rejected_before_expansion(#[case] count: usize, #[case] size: usize) {
    let service = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let inputs = serde_json::to_string(&vec!["a"; count]).unwrap();
    let extra = "a".repeat(size);
    let body = format!(r#"{{"model":"emb","input":{inputs},"custom":"{extra}"}}"#);
    let router = endpoint(service.address, TITAN, REGION_KEY);
    let answer = post(router, &body, StatusCode::BAD_REQUEST).await;
    assert_failure(&answer, "400", "invalid_request_error");
    assert!(matches!(service.finish(), Err(FixtureError::NoRequest)));
}
#[tokio::test]
async fn sagemaker_decodes_token_lists() {
    let (listener, router) = sagemaker_gateway().await;
    let response = reply("200 OK", &[], VECTOR);
    let serve = sagemaker_request(listener, response);
    let upstream = timeout(Duration::from_secs(10), serve);
    let request = r#"{"model":"emb","input":[[15339]]}"#;
    let (received, answer) = join(upstream, post(router, request, StatusCode::OK)).await;
    check_reply(&answer, (1, 0, 1));
    check_body(&received.unwrap().1, r#"{"inputs":["hello"]}"#);
}
#[tokio::test]
async fn cohere_uses_the_full_response_limit_for_one_batch() {
    let vector = vec![0.25_f64; 512];
    let vectors = serde_json::to_string(&vec![vector.clone(); 96]).unwrap();
    let body =
        format!(r#"{{"embeddings":{vectors},"meta":{{"billed_units":{{"input_tokens":96}}}}}}"#);
    let service = serve(reply("200 OK", &[], &body), Duration::ZERO).unwrap();
    let inputs = serde_json::to_string(&vec!["a"; 96]).unwrap();
    let request = format!(r#"{{"model":"emb","input":{inputs},"input_type":"search_query"}}"#);
    let router = endpoint(service.address, COHERE, REGION_KEY);
    let bytes = post(router, &request, StatusCode::OK).await;
    let answer: MockEmbeddingReply = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.data.len(), 96);
    assert_eq!(answer.data[95].embedding, vector);
    assert_eq!(answer.usage.total, 96);
    assert!(service.finish().unwrap().body.contains(&inputs));
}
#[rstest]
#[case::cohere("cohere.embed-english-v3", 8192)]
#[case::titan("amazon.titan-embed-text-v2:0", 8174)]
#[tokio::test]
async fn bedrock_batch_at_both_limits_reaches_the_provider(
    #[case] model: &str,
    #[case] size: usize,
) {
    let mut items = vec!["a".to_owned(); 2048];
    items[0] = "a".repeat(2048);
    let inputs = serde_json::to_string(&items).unwrap();
    let extra = "a".repeat(size);
    let body = format!(r#"{{"model":"emb","input":{inputs},"custom":"{extra}"}}"#);
    let service = serve(reply("429 Too Many Requests", &[], "{}"), Duration::ZERO).unwrap();
    let router = endpoint(service.address, &format!("bedrock/{model}"), REGION_KEY);
    let answer = post(router, &body, StatusCode::TOO_MANY_REQUESTS).await;
    assert_failure(&answer, "429", "throttling_error");
    let sent = service.finish().unwrap();
    if model.starts_with("cohere") {
        assert!(sent.body.contains(&inputs));
    } else {
        let options = format!(r#"{{"custom":"{extra}"}}"#);
        let options_bytes = items.len().checked_mul(options.len()).unwrap();
        let total = inputs.len().checked_add(options_bytes);
        assert_eq!(total, Some(0x0100_0000_usize));
        assert!(sent.body.contains(&extra));
    }
}
#[rstest]
#[case::sage("sagemaker/hf", "aws_region_name: us-east-1")]
#[case::foundry("azure_ai/embed", "azure_ad_token: token")]
fn explicit_embedding_deployment_ids_survive_credential_binding(
    #[case] model: &str,
    #[case] auth: &str,
) {
    let params = format!("model: {model}, {auth}");
    let state = paired([params.as_str(); 2], ["id: pinned", ""]);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let (row, _) = super::resolve(&state, &catalog.models[0]).unwrap();
    assert_eq!(row.model_id, "pinned");
    assert!(state.executor.client.deployments.contains_key("pinned"));
}
#[test]
fn unknown_unqualified_embeddings_do_not_select_bedrock() {
    let executor = super::embedding_executor();
    let mut row = executor.deployments[0].clone();
    row.provider = Provider::Unsupported {
        model: "absent-from-the-catalog".to_owned(),
    };
    assert!(Adapter::select(&row, &executor.model_cost).is_none());
}
