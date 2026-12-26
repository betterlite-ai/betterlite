#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use rstest::rstest;

use super::{
    CallExecutors, EMBED_CONFIG, FakeEmbeddings, assemble, completion_parts, installed,
    json_request, object, proxy_seam, sdk_call,
};
use betterlite_provider::api::vector_store_contracts::config::{EmbeddingEntry, Params};
use betterlite_router_ports::call_ports::call_types::vector::VectorContext;
use opentelemetry::Context as TraceContext;

struct Query;

#[async_trait]
impl GenericCallExecutor for Query {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let scope = TraceContext::current();
        let context = scope.get::<VectorContext>().unwrap();
        assert!(context.router.is_some());
        let entry = if request.call_type == "avector_store_search" {
            EmbeddingEntry::Aembedding
        } else {
            EmbeddingEntry::Embedding
        };
        let result = context
            .embedding
            .embed(entry, "embed", "needle", &Params::new())
            .await
            .unwrap();
        Ok(GenericOutcome::Json(Json::Text(result.model)))
    }
}
#[rstest]
#[case::blocking("vector_store_search", "embedding")]
#[case::asynchronous("avector_store_search", "aembedding")]
#[tokio::test]
async fn call_types_search_embeds_with_request_metadata(
    #[case] search: &str,
    #[case] embedding: &str,
) {
    let state = installed(EMBED_CONFIG);
    let executor = Arc::new(FakeEmbeddings {
        failure: None,
        seen: Mutex::new(Vec::new()),
    });
    let shared = Arc::clone(&executor);
    let entries: CallExecutors = vec![
        (search.to_owned(), Arc::new(Query)),
        (embedding.to_owned(), shared),
    ];
    let calls = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        completion_parts(&state).unwrap(),
        entries,
        sdk_call(&state),
    )
    .unwrap();
    let input =
        json_request(r#"{"metadata":{"tag":"other"},"litellm_metadata":{"tag":"request"}}"#);
    let outcome = calls.call_types.call(search, input).await.unwrap();
    let GenericOutcome::Json(Json::Text(model)) = outcome else {
        panic!("no embedding result")
    };
    assert_eq!(model, "text-embedding-3-small");
    let seen = executor.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        object(seen[0].get("metadata"))["tag"],
        Json::Text("request".to_owned())
    );
}
