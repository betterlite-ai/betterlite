#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::user_router_ports::UserRouterPorts;
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use tokio::task::JoinSet;

use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;

fn upstream() -> Serving {
    let body =
        r#"{"object":"video","id":"video_1","status":"queued","created_at":1,"model":"sora-2"}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

// config.yaml lists the same model_name on the proxy mock; ConfigLoader joins a thread, so the state builds off the runtime
pub(in crate::app::inference::user_router) async fn proxy_source(
    name: &'static str,
    model: &'static str,
    proxy: SocketAddr,
) -> UserRouterSource {
    let config = format!(
        "model_list:\n  - model_name: {name}\n    litellm_params: {{model: {model}, api_key: sk-config, api_base: 'http://{proxy}/v1'}}\nrouter_settings:\n  num_retries: 0\n"
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || {
        let state = state_from(&config, &BTreeMap::new());
        let installed = state.shared.router.install_from_config(
            &state.config,
            false,
            RouterConstruction::default(),
        );
        assert!(installed.unwrap());
        state
    });
    UserRouterSource {
        state: tasks.join_next().await.unwrap().unwrap(),
    }
}

#[tokio::test]
async fn video_port_generates_on_the_users_row() {
    let user = upstream();
    let proxy = upstream();
    let source = proxy_source("movies", "openai/sora-2", proxy.address).await;
    let document = format!(
        r#"{{"model_list":[{{"model_name":"movies","litellm_params":{{"model":"openai/sora-2","api_key":"sk-user","api_base":"http://{}/v1"}}}}]}}"#,
        user.address
    );
    let port: Arc<dyn VideoRouterCalls> = UserRouterPorts::<dyn VideoRouterCalls>::for_config(
        &source,
        serde_json::from_str(&document).unwrap(),
    )
    .await
    .unwrap();
    let args = VideoCallArgs {
        fields: serde_json::from_str(r#"{"model":"movies","prompt":"a red ball"}"#).unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let VideoReply::Json(video) = port.avideo_generation("movies", args).await.unwrap() else {
        panic!("expected a video object")
    };
    assert_eq!(video["status"], "queued");
    let sent = captured(user).await.unwrap();
    assert_eq!(sent.line, "POST /v1/videos HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-user")
    );
    assert!(sent.body.contains("a red ball"));
    assert!(matches!(
        captured(proxy).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn video_port_refuses_a_config_that_is_not_an_object() {
    let proxy = upstream();
    let source = proxy_source("movies", "openai/sora-2", proxy.address).await;
    let document = serde_json::from_str(r#""text""#).unwrap();
    let Err(refusal) = UserRouterPorts::<dyn VideoRouterCalls>::for_config(&source, document).await
    else {
        panic!("a user_config that is not an object is refused")
    };
    assert_eq!(refusal.status(), 400);
    assert!(matches!(
        captured(proxy).await,
        Err(FixtureError::NoRequest)
    ));
}
