use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::{ANSWER, PLAIN, parts, upstream};
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::provider_call::embedding::provider_embedding;
use crate::state::ServerState;

const STREAMED: &str = r#"{"model":"g","messages":[],"stream":true}"#;
// a streamed chat decodes its answer as server-sent events
const CHUNKS: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
const SECOND: &str = r#"{"model":"second","messages":[]}"#;
const EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"embed","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// the server over a Shared whose live reader is a recording Vault manager limited to hosted_keys
struct Live {
    state: ServerState,
    reader: Arc<RecordingReader>,
}

async fn live_server(source: &str, hosted_keys: &[&str], environment: &[(&str, &str)]) -> Live {
    let (config, executor, mut shared) = parts(source, &BTreeMap::new());
    for (name, value) in environment {
        shared
            .live_secrets
            .environment
            .lock()
            .await
            .insert((*name).to_owned(), (*value).to_owned());
    }
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(String::from("AZURE_API_KEY"), String::from("vault-key"));
    shared.live_secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted_keys.iter().map(|name| (*name).to_owned()).collect()),
        Arc::clone(&shared.live_secrets.environment),
    );
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    Live { state, reader }
}

// litellm_settings names the base and the version and no key, so the key is read when the call runs
fn settings_source(base: &str) -> String {
    format!(
        "litellm_settings:\n  api_base: '{base}'\n  api_version: '2024-06-01'\nmodel_list:\n  - {{model_name: g, litellm_params: {{model: azure/up}}}}\n"
    )
}

async fn bound() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    (listener, base)
}

fn reads(live: &Live) -> Vec<String> {
    live.reader.reads.lock().unwrap().clone()
}

// one chat through the chat route, answered by the mock upstream, and the request the upstream saw
async fn chat(live: &Live, listener: TcpListener, body: &'static str, answer: &str) -> String {
    let calls = ChatCalls::new(
        &live.state.config,
        Arc::clone(&live.state.executor),
        &live.state,
    )
    .unwrap();
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let router = chat_routes_with_call_id(Arc::new(calls), false).unwrap();
    let (seen, answered) = tokio::join!(upstream(listener, (200, answer)), router.oneshot(request));
    assert_eq!(answered.unwrap().status().as_u16(), 200, "{seen}");
    seen
}

// main.py L1375-L1379: the manager answers the hosted AZURE_API_KEY, for a buffered and a streamed chat
#[rstest]
#[case::buffered(PLAIN, ANSWER)]
#[case::streamed(STREAMED, CHUNKS)]
#[tokio::test]
async fn live_azure_chat_sends_the_managers_key(
    #[case] body: &'static str,
    #[case] answer: &'static str,
) {
    let (listener, base) = bound().await;
    let live = live_server(&settings_source(&base), &["AZURE_API_KEY"], &[]).await;
    let seen = chat(&live, listener, body, answer).await;
    assert!(seen.contains("api-key: vault-key"), "{seen}");
    assert_eq!(reads(&live), ["AZURE_API_KEY"]);
}

// the second chat reads the manager again, so a rotated key reaches it without a restart
#[tokio::test]
async fn live_azure_chat_reads_a_changed_answer() {
    let (first_listener, first_base) = bound().await;
    let (second_listener, second_base) = bound().await;
    let source = format!(
        "litellm_settings:\n  api_version: '2024-06-01'\nmodel_list:\n  - {{model_name: g, litellm_params: {{model: azure/up, api_base: '{first_base}'}}}}\n  - {{model_name: second, litellm_params: {{model: azure/up, api_base: '{second_base}'}}}}\n"
    );
    let live = live_server(&source, &["AZURE_API_KEY"], &[]).await;
    let first = chat(&live, first_listener, PLAIN, ANSWER).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(String::from("AZURE_API_KEY"), String::from("rotated-key"));
    let second = chat(&live, second_listener, SECOND, ANSWER).await;
    assert!(first.contains("api-key: vault-key"), "{first}");
    assert!(second.contains("api-key: rotated-key"), "{second}");
}

// main.py L6464: the embedding branch reads AZURE_API_KEY through the same manager
#[tokio::test]
async fn live_azure_embedding_sends_the_managers_key() {
    let (listener, base) = bound().await;
    let live = live_server(&settings_source(&base), &["AZURE_API_KEY"], &[]).await;
    let deployment = live.state.executor.deployments.first().unwrap();
    let request = EmbeddingRequest::parse(br#"{"model":"g","input":"hello"}"#).unwrap();
    let call = provider_embedding(
        &live.state.executor,
        deployment,
        &request,
        &live.state.azure_runtime.composition,
        None,
    );
    let (seen, answered) = tokio::join!(upstream(listener, (200, EMBEDDING_ANSWER)), call);
    answered.unwrap();
    assert!(seen.contains("api-key: vault-key"), "{seen}");
    assert_eq!(reads(&live), ["AZURE_API_KEY"]);
}

// a name outside hosted_keys reads the Shared environment, so the manager never sees AZURE_API_KEY
#[tokio::test]
async fn live_azure_chat_reads_unhosted_names_from_the_shared_environment() {
    let (listener, base) = bound().await;
    let live = live_server(
        &settings_source(&base),
        &["AZURE_OPENAI_API_KEY"],
        &[("AZURE_API_KEY", "environment-key")],
    )
    .await;
    let seen = chat(&live, listener, PLAIN, ANSWER).await;
    assert!(seen.contains("api-key: environment-key"), "{seen}");
    assert_eq!(reads(&live), ["AZURE_OPENAI_API_KEY"]);
}

// an openai deployment prepares as before and asks the manager for nothing
#[tokio::test]
async fn live_azure_openai_chat_records_no_read() {
    let (listener, base) = bound().await;
    let source = format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: '{base}', api_key: own-key}}}}\n"
    );
    let live = live_server(&source, &["AZURE_API_KEY"], &[]).await;
    let seen = chat(&live, listener, PLAIN, ANSWER).await;
    assert!(seen.contains("authorization: bearer own-key"), "{seen}");
    assert!(reads(&live).is_empty());
}
