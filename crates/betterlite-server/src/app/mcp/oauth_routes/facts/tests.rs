#![cfg(test)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::header::{ACCEPT, CONTENT_TYPE, HOST, HeaderName};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::idp_token_exchange::{PrerequisiteSwitch, TokenExchangePrerequisites};
use betterlite_server_mcp::mcp::oauth_protected::{
    GatewayFacts as _, GetFailure, RequestFacts as _, UpstreamGet as _,
};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{ConfiguredGateway, OriginFacts};
use crate::app::mcp::oauth_flows::upstream::UpstreamOauthClient;
use crate::routes::mcp_byok_oauth::RequestBaseUrl as _;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::refused_port;

const METADATA: &str = r#"{"resource":"https://upstream.example.test/mcp"}"#;

fn facts(proxy_base_url: &str) -> OriginFacts {
    OriginFacts {
        network: Arc::new(TrustedNetworkSettings {
            proxy_base_url: proxy_base_url.to_owned(),
            use_x_forwarded_for: false,
            trusted_proxy_ranges: None,
            mcp_trusted_proxy_ranges: None,
            mcp_xff_num_trusted_hops: None,
        }),
    }
}

fn parts() -> Parts {
    let mut request = Request::builder()
        .uri("/.well-known/oauth-protected-resource")
        .header(HOST, "proxy.example.test:4000")
        .body(())
        .unwrap();
    let peer: SocketAddr = "10.1.2.3:51000".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    request.into_parts().0
}

async fn metadata(headers: HeaderMap) -> (StatusCode, [(HeaderName, &'static str); 1], String) {
    let accept = headers[ACCEPT].to_str().unwrap().to_owned();
    (
        StatusCode::OK,
        [(CONTENT_TYPE, "application/json")],
        format!("{METADATA}|{accept}"),
    )
}

async fn upstream(tasks: &mut JoinSet<()>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().route("/.well-known/oauth-protected-resource", get(metadata));
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    address
}

fn oauth_client() -> UpstreamOauthClient {
    UpstreamOauthClient {
        client: state_for(&empty_config()).shared.http.clone(),
        deadline: Duration::from_secs(5),
    }
}

#[test]
fn the_base_url_and_the_client_ip_come_from_the_request() {
    let origin = facts("");
    let request = parts();
    assert_eq!(
        origin.request_base_url(&request),
        "http://proxy.example.test:4000"
    );
    assert_eq!(origin.base_url(&request), "http://proxy.example.test:4000");
    assert_eq!(origin.client_ip(&request).as_deref(), Some("10.1.2.3"));
}

#[test]
fn the_proxy_base_url_replaces_the_request_host() {
    let origin = facts("https://gateway.example.test/");
    let request = parts();
    assert_eq!(
        origin.request_base_url(&request),
        "https://gateway.example.test"
    );
    assert_eq!(origin.base_url(&request), "https://gateway.example.test");
}

#[test]
fn the_configured_gateway_answers_what_it_was_built_with() {
    let gates = TokenExchangePrerequisites {
        jwt_auth_enabled: PrerequisiteSwitch(true),
        has_database: PrerequisiteSwitch(false),
        maps_jwts_to_virtual_keys: PrerequisiteSwitch(true),
    };
    let gateway = ConfiguredGateway {
        jwt_issuers: vec!["https://idp.example.test".to_owned()],
        token_exchange: gates,
    };
    assert_eq!(gateway.jwt_issuers(), ["https://idp.example.test"]);
    let read = gateway.token_exchange();
    assert!(read.jwt_auth_enabled.0);
    assert!(!read.has_database.0);
    assert!(read.maps_jwts_to_virtual_keys.0);
}

#[tokio::test]
async fn the_get_sends_the_accept_header_and_returns_status_and_body() {
    let mut tasks = JoinSet::new();
    let address = upstream(&mut tasks).await;
    let found = format!("http://{address}/.well-known/oauth-protected-resource");
    let reply = oauth_client()
        .get(&found, "application/json")
        .await
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(
        String::from_utf8(reply.body).unwrap(),
        format!("{METADATA}|application/json")
    );
    let missing = format!("http://{address}/.well-known/oauth-protected-resource/mcp");
    let absent = oauth_client()
        .get(&missing, "application/json")
        .await
        .unwrap();
    assert_eq!(absent.status, 404);
}

#[tokio::test]
async fn a_refused_connection_is_a_transport_failure() {
    let refused = refused_port();
    let url = format!(
        "http://{}/.well-known/oauth-protected-resource",
        refused.address
    );
    let failure = oauth_client()
        .get(&url, "application/json")
        .await
        .unwrap_err();
    assert!(matches!(failure, GetFailure::Transport(_)), "{failure}");
}

#[tokio::test]
async fn a_url_that_does_not_parse_is_not_a_transport_failure() {
    let failure = oauth_client()
        .get("not a url", "application/json")
        .await
        .unwrap_err();
    assert!(matches!(failure, GetFailure::Other(_)), "{failure}");
}
