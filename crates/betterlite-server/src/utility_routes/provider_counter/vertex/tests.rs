#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::Config;
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use betterlite_vertex::google_token_counter::counter::StudioTokenCounter;
use rcgen::{CertificateParams, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt as _;

use super::{VertexCounter, VertexPin, first_credential, first_text, route_runtime};
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::utility_routes::TokenCountResponse;
use crate::utility_routes::metadata::MetadataState;
use crate::utility_routes::provider_counter::count::ProviderCounter;
use crate::utility_routes::provider_counter::{CounterLookup, ProviderChoice, counter_for};
use crate::utility_routes::routes;
use crate::utility_routes::tests::router_selection::routed;
use crate::utility_routes::token_count::select;

const VERTEX_HOST: &str = "us-central1-aiplatform.googleapis.com";
const SERVICE_ACCOUNT_KEY: &str = include_str!("fixtures/service_account_key.pem");

#[tokio::test]
async fn db_override_user_url_validation_vertex_media() {
    let state = state_for(&empty_config());
    let (_, _, fetcher) = route_runtime(&state).unwrap();
    let server = serve(
        reply("200 OK", &[("content-type", "image/png")], "abc"),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://{}/counter.png", server.address);
    assert!(matches!(
        fetcher.convert(&url).await,
        Err(ImageFetchError::Rejected { .. })
    ));
    state
        .shared
        .config_sync
        .runtime_overrides
        .set_user_url_validation(false);
    assert_eq!(
        fetcher.convert(&url).await.unwrap(),
        "data:image/png;base64,YWJj"
    );
    server.finish().unwrap();
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .expect("the test config parses")
}

// a service account that signs its own token, with a universe domain no token request ever reaches
fn service_account_document() -> String {
    let key = SERVICE_ACCOUNT_KEY.replace('\n', "\\n");
    format!(
        r#"{{"type":"service_account","project_id":"oracle-project","private_key_id":"key-id","private_key":"{key}","client_email":"sa@oracle-project.iam.gserviceaccount.com","universe_domain":"oracle.example"}}"#
    )
}

fn request_body(model: &str) -> Body {
    Body::from(format!(
        r#"{{"model":"{model}","messages":[{{"role":"user","content":"hello"}}]}}"#
    ))
}

async fn post_counter(state: &Arc<ServerState>, model: &str) -> (StatusCode, Vec<u8>) {
    post_body(
        state,
        "/utils/token_counter?call_endpoint=true",
        request_body(model),
    )
    .await
}

async fn post_body(state: &Arc<ServerState>, path: &str, body: Body) -> (StatusCode, Vec<u8>) {
    let app = routes().with_state(Arc::clone(state));
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(body)
        .expect("the test request builds");
    let answer = app.oneshot(request).await.expect("the route answers");
    let status = answer.status();
    let payload = to_bytes(answer.into_body(), usize::MAX)
        .await
        .expect("the answer body reads");
    (status, payload.to_vec())
}

fn answer_from(body: &[u8]) -> TokenCountResponse {
    serde_json::from_slice(body).expect("the route answers a token count")
}

fn vertex_state(address: SocketAddr) -> Arc<ServerState> {
    let credentials = service_account_document();
    let config = config(&format!(
        "model_list:\n  - model_name: gemini-2.5-flash\n    litellm_params:\n      model: vertex_ai/gemini-2.5-flash\n      vertex_project: oracle-project\n      vertex_location: us-central1\n      vertex_credentials: '{credentials}'\n"
    ));
    let state = state_with_resolved_client(&config, VERTEX_HOST, address);
    assert!(install_router(&state, false));
    state
}

async fn deployment_choice(model: &str) -> ProviderChoice {
    let config = config(&format!(
        "model_list:\n  - model_name: test-model\n    litellm_params:\n      model: {model}\n      api_key: sk-test\n"
    ));
    let state = routed(&config);
    let picked = select(&state, "test-model").await.unwrap();
    let (_deployment, choice) = picked.counter(&state).unwrap();
    choice
}

// the Vertex count TLS URL is fixed, so the test client resolves its host to the fixture instead of the api_base
fn state_with_resolved_client(
    config: &Config,
    host: &str,
    address: SocketAddr,
) -> Arc<ServerState> {
    let state = state_for(config);
    let mut proxied = state.shared.client.clone();
    proxied.client = base_builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true)
        .resolve(host, address)
        .build()
        .expect("the resolving test client builds");
    let mut resolved_shared = shared(
        Arc::clone(&state.shared.model_cost),
        state.shared.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state builds");
    resolved_shared.client = proxied;
    let shared = Arc::new(resolved_shared);
    Arc::new(ServerState::new(
        config,
        Arc::clone(&state.executor),
        shared,
    ))
}

fn server_identity() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let key = KeyPair::generate().expect("the test key generates");
    let params =
        CertificateParams::new(vec![String::from("localhost")]).expect("the name is valid");
    let certificate = params.self_signed(&key).expect("the certificate signs");
    (
        certificate.der().clone(),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    )
}

async fn tls_server() -> (TcpListener, TlsAcceptor, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener binds");
    let address = listener.local_addr().expect("the listener address");
    let (certificate, private_key) = server_identity();
    let origin = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the provider is complete")
        .with_no_client_auth()
        .with_single_cert(vec![certificate], private_key)
        .expect("the test certificate is valid");
    (listener, TlsAcceptor::from(Arc::new(origin)), address)
}

// the head, line and body the count request carried, after the count answer is written
async fn serve_count(
    listener: &TcpListener,
    acceptor: &TlsAcceptor,
    status: &str,
    answer: &str,
) -> (String, String, String) {
    let (socket, _) = listener.accept().await.expect("the count arrives");
    let mut stream = acceptor.accept(socket).await.expect("the count handshakes");
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        received.push(stream.read_u8().await.expect("the head reads"));
    }
    let head = String::from_utf8(received).expect("the head is UTF-8");
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |value| value.trim().parse().expect("the length parses"));
    let mut sent = vec![0_u8; length];
    stream.read_exact(&mut sent).await.expect("the body reads");
    let response = format!(
        "{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("the reply writes");
    stream.shutdown().await.expect("the reply closes");
    let line = head.lines().next().unwrap_or_default().to_owned();
    (
        line,
        head,
        String::from_utf8(sent).expect("the body is UTF-8"),
    )
}

fn count_url(location: &str) -> String {
    format!(
        "POST /v1/projects/oracle-project/locations/{location}/publishers/google/models/gemini-2.5-flash:countTokens HTTP/1.1"
    )
}

// both halves of one count exchange, under a deadline so a request that never arrives fails the test at once
async fn exchange_count(
    listener: &TcpListener,
    acceptor: &TlsAcceptor,
    response: (&str, &str),
    state: &Arc<ServerState>,
    model: &str,
) -> ((String, String, String), (StatusCode, Vec<u8>)) {
    let deadline = Duration::from_secs(30);
    let (served, answered) = tokio::join!(
        timeout(
            deadline,
            serve_count(listener, acceptor, response.0, response.1)
        ),
        timeout(deadline, post_counter(state, model)),
    );
    (
        served.expect("the count exchange ends"),
        answered.expect("the count exchange ends"),
    )
}

#[tokio::test]
async fn a_vertex_deployment_counts_through_count_tokens() {
    let (listener, acceptor, address) = tls_server().await;
    let state = vertex_state(address);
    let (served, answered) = exchange_count(
        &listener,
        &acceptor,
        ("HTTP/1.1 200 OK", r#"{"totalTokens":7}"#),
        &state,
        "gemini-2.5-flash",
    )
    .await;
    let (status, body) = answered;
    let (line, head, sent) = served;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(line, count_url("us-central1"));
    assert!(
        head.to_ascii_lowercase()
            .contains("authorization: bearer ey"),
        "{head}"
    );
    // the count body carries the converted history; serde's value round trip sorts the keys, and key order carries no meaning
    assert_eq!(
        serde_json::from_str::<Json>(&sent).expect("the count body is JSON"),
        serde_json::from_str::<Json>(
            r#"{"contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#
        )
        .expect("the expected count body is JSON")
    );
    let answer = answer_from(&body);
    assert_eq!(answer.total_tokens, 7);
    assert_eq!(answer.model_used, "gemini-2.5-flash");
    assert_eq!(answer.request_model, "gemini-2.5-flash");
    assert!(answer.tokenizer_type.is_empty());
}

#[tokio::test]
async fn a_vertex_reply_without_total_tokens_counts_locally() {
    let (listener, acceptor, address) = tls_server().await;
    let state = vertex_state(address);
    let (served, answered) = exchange_count(
        &listener,
        &acceptor,
        ("HTTP/1.1 200 OK", "{}"),
        &state,
        "gemini-2.5-flash",
    )
    .await;
    assert_eq!(served.0, count_url("us-central1"));
    let (status, body) = answered;
    assert_eq!(status, StatusCode::OK);
    let answer = answer_from(&body);
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
    assert!(answer.total_tokens > 0);
}

// supplied contents win over the messages, and the count body never carries the tools or the system
#[tokio::test]
async fn supplied_contents_skip_the_message_conversion() {
    let (listener, acceptor, address) = tls_server().await;
    let state = vertex_state(address);
    let body = Body::from(
        r#"{"model":"gemini-2.5-flash","messages":[{"role":"user","content":"hello"}],"contents":[{"role":"user","parts":[{"text":"from contents"}]}],"tools":[{"type":"function","function":{"name":"f"}}],"system":"be nice"}"#,
    );
    let deadline = Duration::from_secs(30);
    let (served_outcome, answered_outcome) = tokio::join!(
        timeout(
            deadline,
            serve_count(
                &listener,
                &acceptor,
                "HTTP/1.1 200 OK",
                r#"{"totalTokens":3}"#
            )
        ),
        timeout(
            deadline,
            post_body(&state, "/utils/token_counter?call_endpoint=true", body)
        ),
    );
    let served = served_outcome.expect("the count exchange ends");
    let answered = answered_outcome.expect("the count exchange ends");
    let (line, _head, sent) = served;
    assert_eq!(line, count_url("us-central1"));
    assert!(sent.contains(r#""text":"from contents""#), "{sent}");
    assert!(!sent.contains(r#""text":"hello""#), "{sent}");
    assert!(!sent.contains("\"tools\""), "{sent}");
    assert!(!sent.contains("be nice"), "{sent}");
    assert_eq!(answered.0, StatusCode::OK);
    let answer = answer_from(&answered.1);
    assert_eq!(answer.total_tokens, 3);
}

#[tokio::test]
async fn a_failed_vertex_count_answers_the_generic_500() {
    let (listener, acceptor, address) = tls_server().await;
    let state = vertex_state(address);
    let (served, answered) = exchange_count(
        &listener,
        &acceptor,
        ("HTTP/1.1 500 Internal Server Error", "{}"),
        &state,
        "gemini-2.5-flash",
    )
    .await;
    assert_eq!(served.0, count_url("us-central1"));
    assert_eq!(answered.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        String::from_utf8(answered.1).expect("the error body is UTF-8"),
        r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
    );
}

// the empty first spellings leave the second aliases, the way LiteLLM's `or` chain reads them
#[tokio::test]
async fn a_partner_model_counts_against_its_publisher_endpoint() {
    let payload = r#"{"input_tokens":11}"#;
    let serving = serve(
        reply("200 OK", &[("content-type", "application/json")], payload),
        Duration::ZERO,
    )
    .expect("the fixture starts");
    let address = serving.address;
    let credentials = service_account_document();
    let config = config(&format!(
        "model_list:\n  - model_name: claude-3-5-sonnet-v2@20241022\n    litellm_params:\n      model: vertex_ai/claude-3-5-sonnet-v2@20241022\n      api_base: http://{address}\n      vertex_project: ''\n      vertex_ai_project: oracle-project\n      vertex_location: ''\n      vertex_ai_location: europe-west1\n      vertex_credentials: ''\n      vertex_ai_credentials: '{credentials}'\n"
    ));
    let state = routed(&config);
    let (status, body) = timeout(
        Duration::from_secs(30),
        post_counter(&state, "claude-3-5-sonnet-v2@20241022"),
    )
    .await
    .expect("the partner count answers");
    let served = serving.finish().expect("the fixture answers");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        served.line,
        "POST /v1/projects/oracle-project/locations/europe-west1/publishers/anthropic/models/count-tokens:rawPredict HTTP/1.1"
    );
    assert!(
        served
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer ey"),
        "{}",
        served.head
    );
    assert!(served.body.contains(r#""model":"claude-3-5-sonnet-v2""#));
    assert!(served.body.contains(r#""content":"hello""#));
    let answer = answer_from(&body);
    assert_eq!(answer.total_tokens, 11);
    assert_eq!(answer.tokenizer_type, "vertex_ai_partner_models");
    assert_eq!(answer.model_used, "claude-3-5-sonnet-v2@20241022");
}

// without call_endpoint the route never reaches the Vertex count API and counts locally
#[tokio::test]
async fn a_vertex_deployment_counts_locally_without_call_endpoint() {
    let (_listener, _acceptor, address) = tls_server().await;
    let state = vertex_state(address);
    let (status, body) = post_body(
        &state,
        "/utils/token_counter",
        request_body("gemini-2.5-flash"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let answer = answer_from(&body);
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
    assert!(answer.total_tokens > 0);
}

#[tokio::test]
async fn an_absent_deployment_counts_locally() {
    let state = state_for(&empty_config());
    let (status, body) = post_counter(&state, "vertex_ai/gemini-2.5-flash").await;
    assert_eq!(status, StatusCode::OK);
    let answer = answer_from(&body);
    assert_eq!(answer.model_used, "vertex_ai/gemini-2.5-flash");
    assert_eq!(answer.request_model, "vertex_ai/gemini-2.5-flash");
    assert_eq!(answer.tokenizer_type, "openai_tokenizer");
    assert!(answer.total_tokens > 0);
}

#[tokio::test]
async fn a_vertex_deployment_chooses_the_vertex_counter() {
    let choice = deployment_choice("vertex_ai/gemini-2.5-flash").await;
    assert!(matches!(choice.counter, Some(ProviderCounter::Vertex(_))));
    assert_eq!(choice.provider.as_deref(), Some("vertex_ai"));
    assert_eq!(choice.model.as_deref(), Some("gemini-2.5-flash"));
}

// LlmProviders has a vertex_ai_beta member, but get_provider_model_info answers no model info for it
#[tokio::test]
async fn a_vertex_ai_beta_deployment_has_no_provider_counter() {
    let choice = deployment_choice("vertex_ai_beta/gemini-2.5-flash").await;
    assert!(choice.counter.is_none());
    assert_eq!(choice.model, None);
    assert_eq!(choice.provider, None);
}

#[tokio::test]
async fn a_registry_only_provider_falls_back_to_the_anthropic_counter() {
    let choice = deployment_choice("veniceai/anthropic-claude").await;
    assert!(matches!(
        choice.counter,
        Some(ProviderCounter::Anthropic(_))
    ));
    assert_eq!(choice.model.as_deref(), Some("anthropic-claude"));
    assert_eq!(choice.provider, None);
}

// an LlmProviders member the counter table does not list gets no fallback, while a counterless one keeps its model
#[test]
fn the_counter_table_separates_counterless_from_unlisted_providers() {
    let state = state_for(&empty_config());
    let metadata = MetadataState::build(&state.config, &state.executor.model_cost.load(), None);
    assert!(matches!(
        counter_for(&state, &metadata, "xai"),
        CounterLookup::WithoutCounter
    ));
    assert!(matches!(
        counter_for(&state, &metadata, "deepseek"),
        CounterLookup::Unlisted
    ));
}

#[test]
fn the_studio_and_vertex_providers_get_their_counters() {
    let state = state_for(&empty_config());
    let metadata = MetadataState::build(&state.config, &state.executor.model_cost.load(), None);
    assert!(matches!(
        counter_for(&state, &metadata, "gemini"),
        CounterLookup::Counter(_)
    ));
    assert!(matches!(
        counter_for(&state, &metadata, "vertex_ai"),
        CounterLookup::Counter(_)
    ));
}

#[test]
fn only_the_matching_google_provider_uses_the_remote_counter() {
    let state = state_for(&empty_config());
    let vertex = ProviderCounter::Vertex(VertexCounter::from_deployment(&state, 0));
    assert!(vertex.should_use(Some("vertex_ai")));
    assert!(!vertex.should_use(Some("gemini")));
    assert!(!vertex.should_use(None));
    let studio = ProviderCounter::Gemini(StudioTokenCounter {
        settings: state.config.sections.studio_identity.clone(),
    });
    assert!(studio.should_use(Some("gemini")));
    assert!(!studio.should_use(Some("vertex_ai")));
}

#[test]
fn the_deployment_pin_reads_the_first_nonempty_alias_spelling() {
    let credentials = service_account_document();
    let config = config(&format!(
        "model_list:\n  - model_name: pinned\n    litellm_params:\n      model: vertex_ai/gemini-2.5-flash\n      vertex_project: ''\n      vertex_ai_project: oracle-project\n      vertex_location: ''\n      vertex_ai_location: europe-west1\n      vertex_credentials: ''\n      vertex_ai_credentials: '{credentials}'\n"
    ));
    let state = state_for(&config);
    let pin = VertexPin::from_chat(&state.executor.deployments[0]);
    assert_eq!(pin.project.as_deref(), Some("oracle-project"));
    assert_eq!(pin.location.as_deref(), Some("europe-west1"));
    assert!(pin.credentials.is_some());
}

#[test]
fn the_first_nonempty_text_wins_the_alias_pair() {
    assert_eq!(first_text(None, None), None);
    assert_eq!(
        first_text(Some("primary"), Some("secondary")),
        Some("primary")
    );
    assert_eq!(first_text(Some(""), Some("secondary")), Some("secondary"));
    assert_eq!(first_text(Some("primary"), Some("")), Some("primary"));
}

#[test]
fn the_first_nonempty_credentials_win_the_alias_pair() {
    let empty = SecretString::from("");
    let primary = SecretString::from("primary-key");
    let secondary = SecretString::from("secondary-key");
    let chosen_secondary =
        first_credential(Some(&empty), Some(&secondary)).expect("the secondary key wins");
    match chosen_secondary {
        ConfiguredCredentials::Text(secret) => assert_eq!(secret.expose_secret(), "secondary-key"),
        ConfiguredCredentials::Source(_) => panic!("the pin keeps the text form"),
    }
    let chosen_primary =
        first_credential(Some(&primary), Some(&empty)).expect("the primary key wins");
    match chosen_primary {
        ConfiguredCredentials::Text(secret) => assert_eq!(secret.expose_secret(), "primary-key"),
        ConfiguredCredentials::Source(_) => panic!("the pin keeps the text form"),
    }
    assert!(first_credential(None, None).is_none());
}
