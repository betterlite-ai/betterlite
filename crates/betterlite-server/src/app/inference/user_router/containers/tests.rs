#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCallError, ContainerReply, ContainerRouteType, ContainerRouterError,
};
use betterlite_core::api::user_router_ports::UserRouterPorts as _;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use rstest::rstest;

use super::ContainerSource;
use crate::app::inference::user_router::video::tests::{Scenario, document, proxy_source, refused};
use crate::auth_context::testing::master_caller;

fn upstream() -> Serving {
    let body = r#"{"id":"cntr_abc","object":"container","created_at":1700000000,"status":"running","expires_after":{"anchor":"last_active_at","minutes":20},"last_active_at":null,"name":"box"}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).unwrap()
}

#[rstest]
#[case::primary(Scenario::Primary)]
#[case::access_denied(Scenario::Restricted)]
#[case::over_budget(Scenario::Spent)]
#[case::allowed_fallback(Scenario::Allowed)]
#[tokio::test]
async fn container_port_creates_on_the_users_row(#[case] scenario: Scenario) {
    let user = upstream();
    let proxy = upstream();
    let factory = ContainerSource {
        source: proxy_source("proxy-model", "openai/gpt-4o", proxy.address).await,
        caller: Arc::new(scenario.caller("proxy-model")),
    };
    let port = factory
        .for_config(document(
            "proxy-model",
            "openai/gpt-4o",
            r#""api_key":"sk-user""#,
        ))
        .await
        .unwrap();
    let args = ContainerCallArgs {
        fields: scenario.fields(r#"{"name":"box","model":"proxy-model"}"#, user.address),
        file: None,
    };
    let result = port.call(ContainerRouteType::Create, args).await;
    if matches!(scenario, Scenario::Restricted | Scenario::Spent) {
        assert!(matches!(
            result.unwrap_err(),
            ContainerCallError::Router(ContainerRouterError::Class(ErrorClass::InternalServer(_)))
        ));
    } else {
        let ContainerReply::Json(JsonValue::Object(container)) = result.unwrap() else {
            panic!("expected a container object")
        };
        assert_eq!(container["name"], "box");
        assert_eq!(container["status"], "running");
    }
    scenario.check(user, proxy, "containers", "box").await;
}

#[rstest]
#[case::api_base("api_base")]
#[case::base_url("base_url")]
#[tokio::test]
async fn container_port_refuses_destination(#[case] field: &str) {
    let target = upstream();
    let factory = ContainerSource {
        source: proxy_source("primary", "openai/gpt-4o", target.address).await,
        caller: Arc::new(master_caller().principal.source_key.0.unwrap()),
    };
    let destination = format!(r#""{field}":"http://{}/v1""#, target.address);
    let config = document("primary", "openai/gpt-4o", &destination);
    refused(&factory, config, field, target).await;
}
