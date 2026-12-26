use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::azure_dispatch::call::Composition;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::shared_state::shared;
use crate::state::regional_runtime;

use super::super::embedding_routes;

const EMBED: &str = r#"{"model":"emb","input":"hello"}"#;

// the supported option each provider maps into its own body
const EMBED_VOLCENGINE: &str = r#"{"model":"emb","input":"hello","user":"route-user"}"#;

const EMBED_DASHSCOPE: &str = r#"{"model":"emb","input":"hello","dimensions":8}"#;

const REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"emb","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

const OAUTH: &str = r#"{"access_token":"oauth-token","expires_at":4102444800000}"#;

#[derive(Deserialize)]
struct EmbeddingReply {
    object: String,
    model: String,
    data: Vec<EmbeddingRecord>,
}

#[derive(Deserialize)]
struct EmbeddingRecord {
    embedding: Vec<f64>,
}

// one request as the upstream saw it: the head text and the body its content-length declares
async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let text = String::from_utf8(head).ok()?;
    let length = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((text, body))
}

// The upstream a case reaches: a GigaChat OAuth token then the embedding, or the embedding alone.
async fn upstream(listener: TcpListener, requests: usize) -> Vec<String> {
    let mut seen = Vec::new();
    for _ in 0..requests {
        let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(2), listener.accept()).await
        else {
            return seen;
        };
        let Some((head, body)) = read_request(&mut stream).await else {
            return seen;
        };
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
            .to_owned();
        let answer = if path.ends_with("/oauth") {
            OAUTH
        } else {
            REPLY
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{answer}",
            answer.len()
        );
        let _written = stream.write_all(response.as_bytes()).await;
        let body_text = String::from_utf8(body).expect("the request body text");
        seen.push(format!("{head}{body_text}"));
    }
    seen
}

fn config(base: &str, model: &str, environment: &BTreeMap<String, String>, key: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: emb\n    litellm_params: {{model: {model}, api_base: '{base}', api_key: {key}}}\n"
    );
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .expect("config")
}

fn embedding_router(executor: &Arc<ChatExecutor>, regional: &regional_runtime::Slot) -> Router {
    embedding_routes(
        Arc::clone(executor),
        None,
        None,
        Runtimes {
            anthropic: None,
            regional: regional.runtime.as_ref().ok(),
            self_hosted: None,
            subscription: None,
            azure: &Arc::new(Composition::default()),
            logging: None,
            legacy: None,
            system_messages_first: false,
        },
    )
}

async fn post(router: Router, body: &str) -> (u16, Vec<u8>) {
    let request = Request::post("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request");
    let response = router.oneshot(request).await.expect("response");
    let status = response.status().as_u16();
    let answer = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body")
        .to_vec();
    (status, answer)
}

#[derive(Clone, Copy)]
enum Scenario {
    Volcengine,
    Dashscope,
    GigachatToken,
    GigachatDeploymentKey,
}

// The deployment, the upstream reads and the body each scenario sends.
struct CaseInputs {
    model: String,
    requests: usize,
    environment: BTreeMap<String, String>,
    key: &'static str,
    embed: &'static str,
}

fn case_inputs(scenario: Scenario, base: &str) -> CaseInputs {
    match scenario {
        Scenario::Volcengine => CaseInputs {
            model: String::from("volcengine/doubao-embedding"),
            requests: 1,
            environment: BTreeMap::new(),
            key: "route-key",
            embed: EMBED_VOLCENGINE,
        },
        Scenario::Dashscope => CaseInputs {
            model: String::from("dashscope/text-embedding-v4"),
            requests: 1,
            environment: BTreeMap::new(),
            key: "route-key",
            embed: EMBED_DASHSCOPE,
        },
        Scenario::GigachatToken => CaseInputs {
            model: String::from("gigachat/EmbeddingsGigaR"),
            requests: 2,
            environment: BTreeMap::from([
                ("GIGACHAT_CREDENTIALS".to_owned(), "route-key".to_owned()),
                ("GIGACHAT_AUTH_URL".to_owned(), format!("{base}/oauth")),
            ]),
            key: "route-key",
            embed: EMBED,
        },
        Scenario::GigachatDeploymentKey => CaseInputs {
            model: String::from("gigachat/EmbeddingsGigaR"),
            requests: 2,
            environment: BTreeMap::from([
                (
                    "GIGACHAT_CREDENTIALS".to_owned(),
                    "env-credentials".to_owned(),
                ),
                ("GIGACHAT_AUTH_URL".to_owned(), format!("{base}/oauth")),
            ]),
            key: "deployment-key",
            embed: EMBED,
        },
    }
}

// One regional embedding call through the route, against the answer its provider sends.
async fn run(scenario: Scenario) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let inputs = case_inputs(scenario, &base);
    let config = config(&base, &inputs.model, &inputs.environment, inputs.key);
    let executor = Arc::new(
        chat_executor(&config, &inputs.environment, StdRng::seed_from_u64(5)).expect("executor"),
    );
    let mut state_shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        inputs.environment.clone(),
    )
    .expect("shared");
    state_shared.live_secrets.environment = Arc::new(AsyncMutex::new(inputs.environment.clone()));
    let regional = regional_runtime::Slot::new(&config, &state_shared);
    let served = embedding_router(&executor, &regional);
    let mut served_upstream = JoinSet::new();
    served_upstream.spawn(upstream(listener, inputs.requests));
    let (status, body) = post(served, inputs.embed).await;
    let seen = served_upstream
        .join_next()
        .await
        .expect("the upstream task")
        .expect("the upstream");
    assert_eq!(status, 200, "{seen:?}");
    let reply: EmbeddingReply = serde_json::from_slice(&body).expect("reply");
    assert_eq!(reply.object, "list");
    assert_eq!(reply.model, "emb");
    assert_eq!(reply.data[0].embedding, vec![0.1_f64]);
    assert_sent(scenario, &seen);
}

fn assert_sent(scenario: Scenario, seen: &[String]) {
    match scenario {
        Scenario::Volcengine => assert_volcengine(seen),
        Scenario::Dashscope => assert_dashscope(seen),
        Scenario::GigachatToken => assert_gigachat_token(seen),
        Scenario::GigachatDeploymentKey => assert_gigachat_deployment_key(seen),
    }
}

fn assert_volcengine(seen: &[String]) {
    let sent = seen.first().expect("the volcengine request");
    assert!(sent.starts_with("POST /api/v3/embeddings"), "{sent}");
    assert!(sent.contains("authorization: Bearer route-key"), "{sent}");
    assert!(sent.contains("\"input\":[\"hello\"]"), "{sent}");
    assert!(sent.contains("\"user\":\"route-user\""), "{sent}");
}

fn assert_dashscope(seen: &[String]) {
    let sent = seen.first().expect("the dashscope request");
    assert!(sent.starts_with("POST /embeddings"), "{sent}");
    assert!(sent.contains("authorization: Bearer route-key"), "{sent}");
    assert!(sent.contains("\"model\":\"text-embedding-v4\""), "{sent}");
    assert!(sent.contains("\"dimensions\":8"), "{sent}");
}

// The OAuth call and the embedding call a GigaChat scenario sends, checked up to the header it authenticated with.
fn assert_gigachat_oauth(seen: &[String], authorization: &str) {
    let token = seen.first().expect("the oauth call");
    assert!(token.starts_with("POST /oauth"), "{token}");
    assert!(token.contains(authorization), "{token}");
    let sent = seen.get(1).expect("the embedding call");
    assert!(sent.starts_with("POST /embeddings"), "{sent}");
    assert!(sent.contains("authorization: Bearer oauth-token"), "{sent}");
}

fn assert_gigachat_token(seen: &[String]) {
    assert_gigachat_oauth(seen, "authorization: Basic route-key");
    let sent = seen.get(1).expect("the embedding call");
    assert!(sent.contains("\"model\":\"EmbeddingsGigaR\""), "{sent}");
}

fn assert_gigachat_deployment_key(seen: &[String]) {
    assert_gigachat_oauth(seen, "authorization: Basic deployment-key");
    let sent = seen.join("\n");
    assert!(!sent.contains("env-credentials"), "{sent}");
}

#[rstest]
#[case::volcengine(Scenario::Volcengine)]
#[case::dashscope(Scenario::Dashscope)]
#[case::gigachat_token(Scenario::GigachatToken)]
#[case::gigachat_deployment_key(Scenario::GigachatDeploymentKey)]
#[tokio::test]
async fn regional_embedding_cases(#[case] scenario: Scenario) {
    run(scenario).await;
}
