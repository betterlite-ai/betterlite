#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::Extension;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_base::auth_context::testing::master_caller;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tower::ServiceExt as _;

use crate::api::rerank_routes::routes;
use crate::api::rerank_routes::tests::{indices, request};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

fn server() -> Arc<ServerState> {
    let environment = BTreeMap::from([(String::from("WATSONX_TOKEN"), String::from("envtoken"))]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("the executor");
    let shared_state = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment.clone(),
    )
    .expect("the shared state");
    // the rerank reads its names from the live map, which the test state leaves empty
    *shared_state
        .live_secrets
        .environment
        .try_lock()
        .expect("no read holds the live map yet") = environment;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

#[tokio::test]
async fn watsonx_route_reaches_the_rerank_upstream() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"rerank-fixed","results":[{"index":1,"score":0.2,"input":{"text":"b"}},{"index":0,"score":0.9,"input":"a"}],"input_token_count":7}"#,
    );
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let body = format!(
        r#"{{"model":"watsonx/cross-encoder/ms-marco-minilm-l-12-v2","api_base":"{base}","api_key":"sk-test","query":"q","documents":["a","b"],"top_n":1,"return_documents":true,"max_tokens_per_doc":16,"project_id":"p-1"}}"#
    );
    let response = routes(&server(), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v1/rerank", &body, Some("request-id")))
        .await
        .expect("the route answers");
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the body reads");
    assert_eq!(status, 200);
    assert_eq!(indices(&bytes), vec![1, 0]);
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line
            .starts_with("POST /ml/v1/text/rerank?version=2024-03-13 "),
        "{}",
        sent.line
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer envtoken"),
        "{}",
        sent.head
    );
}
