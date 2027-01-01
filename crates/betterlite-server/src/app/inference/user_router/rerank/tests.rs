#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::user_router_ports::UserRouterPorts as _;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use rand::rngs::StdRng;
use rand::{Rng as _, SeedableRng as _};

use crate::api::rerank_routes::UserRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;
use crate::auth_context::testing::master_caller;

fn upstream() -> Serving {
    let body = r#"{"id":"user-result","results":[{"index":0,"relevance_score":0.9}]}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

async fn source_for(proxy: SocketAddr, user: SocketAddr) -> UserRouterSource {
    let config = format!(
        "model_list:\n  - model_name: rank\n    litellm_params: {{model: cohere/rerank-english-v3.0, api_key: sk-config, api_base: 'http://{proxy}'}}\n"
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("COHERE_API_BASE".to_owned(), format!("http://{user}"));
    UserRouterSource { state }
}

#[tokio::test]
async fn rerank_forks_the_server_rng() {
    let source = UserRouterSource {
        state: state_from("model_list: []", &BTreeMap::new()),
    };
    let user = source
        .build_for_call(serde_json::from_str("{}").unwrap())
        .await
        .unwrap();
    let random = &source.state.executor.random;
    let seed = 83_u64;
    let mut expected = StdRng::seed_from_u64(seed);
    *random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let data = serde_json::from_str(
        r#"{"model":"missing","query":"q","documents":["a"],"num_retries":0}"#,
    )
    .unwrap();
    let caller = master_caller().principal.source_key.0.unwrap();
    user.arerank(rerank_args(&data).unwrap(), &caller)
        .await
        .unwrap_err();
    let _fork = StdRng::from_rng(&mut expected);
    assert_eq!(random.lock().unwrap().next_u64(), expected.next_u64());
}

#[tokio::test]
async fn rerank_port_selects_the_users_cohere_row() {
    let user = upstream();
    let proxy = upstream();
    let source = source_for(proxy.address, user.address).await;
    let document = r#"{"model_list":[{"model_name":"rank","litellm_params":{"model":"cohere/rerank-english-v3.0","api_key":"sk-user"}}]}"#;
    let port: Arc<dyn UserRerank> = source
        .for_config(serde_json::from_str(document).unwrap())
        .await
        .unwrap();
    let data = serde_json::from_str(
        r#"{"model":"rank","query":"q","documents":["a"],"litellm_call_id":"user-rerank"}"#,
    )
    .unwrap();
    let caller = master_caller().principal.source_key.0.unwrap();
    let response = port
        .arerank(rerank_args(&data).unwrap(), &caller)
        .await
        .unwrap();
    assert_eq!(response.id.as_deref(), Some("user-result"));
    let sent = user.finish().unwrap();
    assert_eq!(sent.line, "POST /v2/rerank HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-user")
    );
    assert!(sent.body.contains("rerank-english-v3.0"));
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}
