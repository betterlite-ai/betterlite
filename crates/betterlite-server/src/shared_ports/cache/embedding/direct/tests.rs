#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderMap, Uri};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::operation::embedding::EmbeddingCallInput;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::{EmbeddingRequest, EmbeddingVector};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::DirectEmbedding;
use crate::routes::tests::state_in;
use crate::server::chat_setup::entry::RowInputs;

async fn cohere(uri: Uri, headers: HeaderMap, body: String) -> &'static str {
    assert_eq!(uri.path(), "/v2/embed");
    assert_eq!(headers["authorization"], "Bearer cohere-fixture-key");
    let request: Json = serde_json::from_str(&body).unwrap();
    let expected: Json = serde_json::from_str(
        r#"{"model":"embed-english-v3.0","texts":["hello"],"input_type":"search_document"}"#,
    )
    .unwrap();
    assert_eq!(request, expected);
    r#"{"embeddings":{"float":[[0.75]]},"meta":{"billed_units":{"input_tokens":1}}}"#
}

#[tokio::test]
async fn direct_embedding_resolves_an_unprefixed_cohere_model() {
    let environment =
        BTreeMap::from([("COHERE_API_KEY".to_owned(), "cohere-fixture-key".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []")
    .unwrap();
    let state = state_in(&config, environment.clone());
    let rows = RowInputs::new(
        &config,
        environment,
        Arc::clone(&state.shared.model_cost),
        Arc::clone(state.embedding_runtimes().azure),
    );
    let direct = DirectEmbedding::new(&state, Arc::new(rows));
    let mut deployment = direct.deployment("embed-english-v3.0").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v2/embed", listener.local_addr().unwrap());
    deployment.override_base(&endpoint).unwrap();
    let mut tasks = JoinSet::new();
    let app = Router::new().fallback(cohere);
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let request =
        EmbeddingRequest::parse(br#"{"model":"embed-english-v3.0","input":"hello"}"#).unwrap();
    let reply = direct
        .gateway
        .unwrap()
        .embed(EmbeddingCallInput {
            deployment,
            request: &request,
        })
        .await
        .unwrap();
    assert_eq!(
        reply.response.data[0].embedding,
        EmbeddingVector::Floats(vec![serde_json::Number::from_f64(0.75_f64).unwrap()])
    );
}
