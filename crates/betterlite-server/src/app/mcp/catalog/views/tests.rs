#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::ptr;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use tower::ServiceExt as _;

use super::list_catalog;
use crate::app::mcp::catalog::access::health_targets;
use crate::routes::tests::{router, state_for};

fn application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-mcp-master, enable_mcp_registry: true}")
    .unwrap();
    router(state_for(&config), Router::new(), Router::new())
}

#[rstest]
#[case::registry("registry.json?client=chat", StatusCode::OK)]
#[case::servers("server", StatusCode::UNAUTHORIZED)]
#[case::server("server/registry.json", StatusCode::UNAUTHORIZED)]
#[case::health("server/health", StatusCode::UNAUTHORIZED)]
#[case::groups("access_groups", StatusCode::UNAUTHORIZED)]
#[case::tools("tools", StatusCode::UNAUTHORIZED)]
#[case::ip("network/client-ip", StatusCode::UNAUTHORIZED)]
#[case::discover("discover", StatusCode::UNAUTHORIZED)]
#[case::openapi("openapi-registry", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn only_registry_is_public(#[case] path: &str, #[case] status: StatusCode) {
    let request = Request::get(format!("/v1/mcp/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
}

#[rstest]
#[case::servers("server", "[]")]
#[case::listing("tools", r#"{"tools":[]}"#)]
#[tokio::test]
async fn master_can_read_catalog(#[case] path: &str, #[case] expected: &str) {
    let request = Request::get(format!("/v1/mcp/{path}"))
        .header(header::AUTHORIZATION, "Bearer sk-mcp-master")
        .body(Body::empty())
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&*bytes, expected.as_bytes());
}

#[tokio::test]
async fn tool_listing_sends_only_auth_and_returns_dumped_tools() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let tools = list_catalog(&auth, |call| {
        assert!(ptr::eq(call.headers.auth.unwrap(), &auth));
        assert!(call.names.is_none());
        assert!(call.client_ip.is_none());
        assert!(call.headers.scope.is_none());
        assert!(call.headers.per_server.is_none());
        assert!(call.headers.fallback.is_none());
        assert!(call.headers.oauth.is_none());
        assert!(call.headers.raw.is_empty());
        assert!(!call.proxy_mode);
        let tool =
            serde_json::from_str(r#"{"name":"docs","title":"Search","inputSchema":{}}"#).unwrap();
        ready(Ok(AggregateToolListing {
            tools: vec![tool],
            outcomes: Vec::new(),
        }))
    })
    .await
    .unwrap();
    assert_eq!(tools.len(), 1);
    let tool = tools.first().unwrap();
    assert_eq!(tool.name, "docs");
    assert_eq!(
        tool.extra.get("title"),
        Some(&Json::Text("Search".to_owned()))
    );
    for name in ["annotations", "_meta", "icons", "outputSchema", "execution"] {
        assert_eq!(tool.extra.get(name), Some(&Json::Null));
    }
}

#[test]
fn health_targets_keep_requested_order_and_exclude_checked_and_denied() {
    let allowed = ["one", "two", "three"].map(str::to_owned);
    let checked = BTreeSet::from(["two".to_owned()]);
    let requested = ["denied", "three", "two", "one"].map(str::to_owned);
    assert_eq!(
        health_targets(&allowed, Some(&requested), &checked),
        ["three", "one"]
    );
    assert_eq!(health_targets(&allowed, None, &checked), ["one", "three"]);
    assert_eq!(
        health_targets(&allowed, Some(&[]), &checked),
        ["one", "three"]
    );
}
