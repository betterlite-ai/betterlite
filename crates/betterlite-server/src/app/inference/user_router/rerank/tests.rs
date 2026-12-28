#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::user_router_ports::UserRouterPorts as _;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};

use crate::api::rerank_routes::RerankRouter;
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;

fn upstream() -> Serving {
    let body = r#"{"id":"user-result","results":[{"index":0,"relevance_score":0.9}]}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

#[tokio::test]
async fn rerank_port_selects_the_users_cohere_row() {
    let user = upstream();
    let proxy = upstream();
    let config = format!(
        "model_list:\n  - model_name: rank\n    litellm_params: {{model: cohere/rerank-english-v3.0, api_key: sk-config, api_base: 'http://{}'}}\n",
        proxy.address
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    let source = UserRouterSource { state };
    let document = format!(
        r#"{{"model_list":[{{"model_name":"rank","litellm_params":{{"model":"cohere/rerank-english-v3.0","api_key":"sk-user","api_base":"http://{}"}}}}]}}"#,
        user.address
    );
    let port: Arc<dyn RerankRouter> = source
        .for_config(serde_json::from_str(&document).unwrap())
        .await
        .unwrap();
    let data = serde_json::from_str(
        r#"{"model":"rank","query":"q","documents":["a"],"litellm_call_id":"user-rerank"}"#,
    )
    .unwrap();
    let response = port.arerank(rerank_args(&data).unwrap()).await.unwrap();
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
