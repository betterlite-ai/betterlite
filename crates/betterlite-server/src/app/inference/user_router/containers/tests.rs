#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCalls, ContainerReply, ContainerRouteType,
};
use betterlite_core::api::user_router_ports::UserRouterPorts;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};

use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;

fn upstream() -> Serving {
    let body = r#"{"id":"cntr_abc","object":"container","created_at":1700000000,"status":"running","expires_after":{"anchor":"last_active_at","minutes":20},"last_active_at":null,"name":"box"}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

fn source_for(proxy: SocketAddr) -> UserRouterSource {
    let config = format!(
        "model_list:\n  - model_name: proxy-model\n    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{proxy}/v1'}}\nrouter_settings:\n  num_retries: 0\n"
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    UserRouterSource { state }
}

#[tokio::test]
async fn container_port_creates_on_the_users_row() {
    let user = upstream();
    let proxy = upstream();
    let source = source_for(proxy.address);
    let document = format!(
        r#"{{"model_list":[{{"model_name":"proxy-model","litellm_params":{{"model":"openai/gpt-4o","api_key":"sk-user","api_base":"http://{}/v1"}}}}]}}"#,
        user.address
    );
    let port: Arc<dyn ContainerCalls> = UserRouterPorts::<dyn ContainerCalls>::for_config(
        &source,
        serde_json::from_str(&document).unwrap(),
    )
    .await
    .unwrap();
    let args = ContainerCallArgs {
        fields: serde_json::from_str(r#"{"name":"box","model":"proxy-model"}"#).unwrap(),
        file: None,
    };
    let ContainerReply::Json(JsonValue::Object(container)) =
        port.call(ContainerRouteType::Create, args).await.unwrap()
    else {
        panic!("expected a container object")
    };
    assert_eq!(container["name"], "box");
    assert_eq!(container["status"], "running");
    let sent = captured(user).await.unwrap();
    assert_eq!(sent.line, "POST /v1/containers HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-user")
    );
    assert!(sent.body.contains("box"));
    assert!(matches!(
        captured(proxy).await,
        Err(FixtureError::NoRequest)
    ));
}
