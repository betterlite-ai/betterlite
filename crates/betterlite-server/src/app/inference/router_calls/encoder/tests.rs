#![cfg(test)]

use std::net::SocketAddr;
use std::sync::{Arc, Weak};

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::GuardrailDetails;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_semantic::EmbedError;
use betterlite_server_mcp::mcp::search_handlers::ports::RouterEmbedders as _;
use rstest::rstest;
use serde::Deserialize;

use super::{EncoderCall, RouterEncoder, router_failure};
use crate::app::inference::router_calls::tests::{installed, sdk_call};
use crate::app::inference::router_calls::{
    CallExecutors, RouterCalls, assemble, blocking_embedding, cache_executor, completion_parts,
    proxy_seam, router_calls,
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
    let calls = production(&state);
    let encoder = RouterEncoder {
        single: Arc::downgrade(&calls.single),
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
    let calls = only(&state, "aembedding");
    let encoder = RouterEncoder {
        single: Arc::downgrade(&calls.single),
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
    let calls = only(&state, "embedding");
    let encoder = RouterEncoder {
        single: Arc::downgrade(&calls.single),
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
    let calls = only(&state, "aembedding");
    let encoder = RouterEncoder {
        single: Arc::downgrade(&calls.single),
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

// the encoder raises the router's exception, so a provider 500 keeps its status on both legs, unlike router_embedder's catch
#[rstest]
#[case::embedding(EncoderCall::Embedding, "embedding")]
#[case::aembedding(EncoderCall::Aembedding, "aembedding")]
#[tokio::test]
async fn encoder_keeps_a_provider_500_as_an_http_error(
    #[case] call: EncoderCall,
    #[case] call_type: &str,
) {
    let served = upstream("500 Internal Server Error", FAILURE);
    let state = installed(&config(served.address));
    let calls = only(&state, call_type);
    let encoder = RouterEncoder {
        single: Arc::downgrade(&calls.single),
        call,
    };
    let error = encoder.embedder("embed").embed(&texts()).await.unwrap_err();
    let EmbedError::Http { status_code, .. } = error else {
        panic!("the provider's 500 lost its status: {error}");
    };
    assert_eq!(status_code, 500_u16);
    let body = sent(served);
    assert_eq!(body.input, texts());
}

#[tokio::test]
async fn encoder_answers_an_error_once_the_router_calls_are_gone() {
    let encoder = RouterEncoder {
        single: Weak::new(),
        call: EncoderCall::Embedding,
    };
    let Err(EmbedError::Other(text)) = encoder.embedder("embed").embed(&texts()).await else {
        panic!("an encoder without router calls embedded");
    };
    assert_eq!(text, "the router calls are gone");
}

fn guardrail() -> GenericError {
    GenericError::from(ErrorClass::GuardrailRaised(Box::new(GuardrailDetails {
        guardrail_name: None,
        message: String::from("blocked by policy"),
        status_code: 403,
        blocked_content: true,
    })))
}

#[test]
fn encoder_failure_keeps_a_classified_status() {
    let EmbedError::Http {
        status_code,
        detail,
    } = router_failure(guardrail())
    else {
        panic!("a classified router failure lost its status");
    };
    assert_eq!(status_code, 403_u16);
    assert_eq!(detail, "blocked by policy");
}

#[rstest]
#[case::plain(
    GenericError::from(plain_error("embedding failed")),
    "embedding failed"
)]
#[case::unknown(
    GenericError::UnknownCallType(String::from("embedding")),
    "no executor is registered for the call type embedding"
)]
fn encoder_failure_without_a_status_is_other(#[case] error: GenericError, #[case] text: &str) {
    let EmbedError::Other(message) = router_failure(error) else {
        panic!("a failure without a status became an HTTP error");
    };
    assert_eq!(message, text);
}

#[tokio::test]
async fn blocking_embedding_runs_the_registered_aembedding_call() {
    let state = installed(&config(SocketAddr::from(([127, 0, 0, 1], 1))));
    let seam = proxy_seam(&state).unwrap();
    let aembedding = cache_executor(&state, &seam);
    let executors: CallExecutors = vec![(String::from("aembedding"), Arc::clone(&aembedding))];
    let (name, executor) = blocking_embedding(&executors, cache_executor(&state, &seam));
    assert_eq!(name, "embedding");
    assert!(Arc::ptr_eq(&executor, &aembedding));
}

#[tokio::test]
async fn blocking_embedding_falls_back_to_the_cache_call() {
    let state = installed(&config(SocketAddr::from(([127, 0, 0, 1], 1))));
    let seam = proxy_seam(&state).unwrap();
    let other = cache_executor(&state, &seam);
    let fallback = cache_executor(&state, &seam);
    let executors: CallExecutors = vec![(String::from("atext_completion"), other)];
    let (name, executor) = blocking_embedding(&executors, Arc::clone(&fallback));
    assert_eq!(name, "embedding");
    assert!(Arc::ptr_eq(&executor, &fallback));
}
