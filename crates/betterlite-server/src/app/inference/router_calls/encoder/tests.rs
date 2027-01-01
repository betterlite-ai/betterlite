#![cfg(test)]

use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_semantic::EmbedError;
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders as _;
use serde::Deserialize;

use super::{EncoderCall, RouterEncoder};
use crate::app::inference::router_calls::tests::{installed, sdk_call};
use crate::app::inference::router_calls::{
    CallExecutors, RouterCalls, assemble, cache_executor, completion_parts, proxy_seam,
    router_calls,
};
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const EMBEDDINGS: &str = r#"{"object":"list","usage":{"total_tokens":2,"prompt_tokens":2},"model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[0.5,1.0]},{"object":"embedding","index":1,"embedding":[2.0,-1.5]}]}"#;
const FAILURE: &str =
    r#"{"error":{"message":"upstream broke","type":"server_error","param":null,"code":null}}"#;

#[derive(Deserialize)]
struct SentBody {
    model: String,
    input: Vec<String>,
}

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: embed\n    model_info:\n      id: embed-one\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

fn upstream(status: &str, body: &str) -> Serving<Vec<Request>> {
    serve_each(vec![reply(status, &JSON_HEADERS, body)]).unwrap()
}

// the production calls, whose blocking embedding executor this task registers
fn production(state: &Arc<ServerState>) -> RouterCalls {
    router_calls(state).unwrap()
}

// calls with one embedding executor under the given call type, over the provider call the cache uses; B10419 owns the production aembedding one
fn only(state: &Arc<ServerState>, call_type: &str) -> RouterCalls {
    let seam = proxy_seam(state).unwrap();
    let executors: CallExecutors = vec![(String::from(call_type), cache_executor(state, &seam))];
    let parts = completion_parts(state).unwrap();
    assemble(state, &seam, parts, executors, sdk_call(state)).unwrap()
}

fn texts() -> Vec<String> {
    vec![String::from("first"), String::from("second")]
}

fn sent(served: Serving<Vec<Request>>) -> SentBody {
    let requests = served.finish().unwrap();
    assert_eq!(requests.len(), 1);
    let request = requests.first().unwrap();
    assert!(request.line.contains("/v1/embeddings"), "{}", request.line);
    serde_json::from_str(&request.body).unwrap()
}

#[tokio::test]
async fn encoder_embedding_sends_the_list_through_the_blocking_call() {
    let served = upstream("200 OK", EMBEDDINGS);
    let state = installed(&config(served.address));
    let encoder = RouterEncoder {
        single: Arc::clone(&production(&state).single),
        call: EncoderCall::Embedding,
    };
    let vectors = encoder.embedder("embed").embed(&texts()).await.unwrap();
    assert_eq!(
        vectors,
        vec![vec![0.5_f64, 1.0_f64], vec![2.0_f64, -1.5_f64]]
    );
    let body = sent(served);
    assert_eq!(body.model, "text-embedding-3-small");
    assert_eq!(body.input, texts());
}

#[tokio::test]
async fn encoder_aembedding_sends_the_list_through_the_async_call() {
    let served = upstream("200 OK", EMBEDDINGS);
    let state = installed(&config(served.address));
    let encoder = RouterEncoder {
        single: Arc::clone(&only(&state, "aembedding").single),
        call: EncoderCall::Aembedding,
    };
    let vectors = encoder.embedder("embed").embed(&texts()).await.unwrap();
    assert_eq!(
        vectors,
        vec![vec![0.5_f64, 1.0_f64], vec![2.0_f64, -1.5_f64]]
    );
    let body = sent(served);
    assert_eq!(body.model, "text-embedding-3-small");
    assert_eq!(body.input, texts());
}

#[tokio::test]
async fn encoder_aembedding_never_reaches_the_blocking_executor() {
    let state = installed(&config(SocketAddr::from(([127, 0, 0, 1], 1))));
    let encoder = RouterEncoder {
        single: Arc::clone(&only(&state, "embedding").single),
        call: EncoderCall::Aembedding,
    };
    let Err(EmbedError::Other(text)) = encoder.embedder("embed").embed(&texts()).await else {
        panic!("the async leg ran the blocking executor");
    };
    assert!(text.contains("aembedding"), "{text}");
}

#[tokio::test]
async fn encoder_embedding_never_reaches_the_async_executor() {
    let state = installed(&config(SocketAddr::from(([127, 0, 0, 1], 1))));
    let encoder = RouterEncoder {
        single: Arc::clone(&only(&state, "aembedding").single),
        call: EncoderCall::Embedding,
    };
    let Err(EmbedError::Other(text)) = encoder.embedder("embed").embed(&texts()).await else {
        panic!("the blocking leg ran the async executor");
    };
    assert!(
        text.contains("embedding") && !text.contains("aembedding"),
        "{text}"
    );
}

#[tokio::test]
async fn encoder_maps_a_provider_500_as_the_router_embedder_does() {
    let served = upstream("500 Internal Server Error", FAILURE);
    let state = installed(&config(served.address));
    let encoder = RouterEncoder {
        single: Arc::clone(&production(&state).single),
        call: EncoderCall::Embedding,
    };
    let error = encoder.embedder("embed").embed(&texts()).await.unwrap_err();
    assert!(matches!(error, EmbedError::Other(_)), "{error}");
    let body = sent(served);
    assert_eq!(body.input, texts());
}
