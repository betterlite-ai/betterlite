#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_server_mcp::mcp::oauth_protected::{
    GatewayFacts as _, GetFailure, RequestFacts as _, UpstreamGet as _,
};
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{Discovery, fetch_error};
use crate::app::mcp::state::McpState;
use crate::routes::mcp_byok_oauth::RequestBaseUrl as _;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::{dead_store, refused_port};

#[tokio::test]
async fn issuer_and_exchange_settings() {
    let lookup = BTreeMap::from([("JWT_ISSUER".to_owned(), "https://env.test".to_owned())]);
    let mut config = ConfigLoader { lookup }
        .load(
            "general_settings:
  litellm_jwtauth:
    issuers:
      - issuer: https://one.test
        audience: api
      - issuer: https://env.test
        audience: cli
      - issuer: https://two.test
        audience: web
",
        )
        .unwrap();
    config.sections.auth_backend_dispatch.enable_jwt_auth.0 = true;
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let facts = Discovery {
        server: state,
        settings: Arc::clone(&mcp.core.settings),
    };
    assert_eq!(
        facts.jwt_issuers(),
        ["https://env.test", "https://one.test", "https://two.test"]
    );
    let inputs = facts.token_exchange();
    assert!(inputs.jwt_auth_enabled.0);
    assert!(!inputs.has_database.0);
    assert!(!inputs.maps_jwts_to_virtual_keys.0);
    assert!(inputs.refusal().is_some());
}

#[rstest]
#[case::unmapped(None, true)]
#[case::virtual_key(Some("key_id"), false)]
#[tokio::test]
async fn exchange_requires_unmapped_jwt(#[case] claim: Option<&str>, #[case] available: bool) {
    let mut config = empty_config();
    config.sections.auth_backend_dispatch.enable_jwt_auth.0 = true;
    config
        .sections
        .jwt_settings
        .virtual_keys
        .virtual_key_claim_field = claim.map(str::to_owned);
    let stores = RoutedStores::writer_only(Arc::new(dead_store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let facts = Discovery {
        server: state,
        settings: Arc::clone(&mcp.core.settings),
    };
    assert!(facts.jwt_issuers().is_empty());
    assert_eq!(facts.token_exchange().refusal().is_none(), available);
    assert_eq!(mcp.oauth.token_exchange_available, available);
}

#[rstest]
#[case::trusted("10.2.0.5:8080", "198.51.100.8", "https://public.test:8443/edge")]
#[case::direct("192.0.2.1:8080", "192.0.2.1", "http://internal.test/edge")]
#[tokio::test]
async fn trusted_peer_sets_ip_and_base(
    #[case] address: &str,
    #[case] ip: &str,
    #[case] base: &str,
) {
    use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
    let mut config = empty_config();
    let network = &mut config.sections.trusted_network;
    network.use_x_forwarded_for = true;
    network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    network.mcp_xff_num_trusted_hops = Some(1);
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let facts = Discovery {
        server: state,
        settings: Arc::clone(&mcp.core.settings),
    };
    let (parts, ()) = Request::get("/discovery")
        .extension(ConnectInfo(address.parse::<SocketAddr>().unwrap()))
        .extension(RequestRootPath("/edge".to_owned()))
        .header(header::HOST, "internal.test")
        .header("x-forwarded-host", "public.test")
        .header("x-forwarded-port", "8443")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-for", "203.0.113.1, 198.51.100.8")
        .body(())
        .unwrap()
        .into_parts();
    assert_eq!(facts.client_ip(&parts).as_deref(), Some(ip));
    assert_eq!(facts.request_base_url(&parts), base);
    assert_eq!(facts.base_url(&parts), base);
}

#[tokio::test]
async fn metadata_get_keeps_reply_bytes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/resource", listener.local_addr().unwrap());
    let service = Router::new().route(
        "/resource",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers[header::ACCEPT], "application/metadata+json");
            (StatusCode::IM_A_TEAPOT, vec![255_u8, 0, 7])
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let client = &mcp.oauth.flows.0.auth.form;
    let reply = client.get(&url, "application/metadata+json").await.unwrap();
    assert_eq!(reply.status, 418);
    assert_eq!(reply.body, [255_u8, 0, 7]);
    tasks.shutdown().await;
}

#[tokio::test]
async fn fetch_distinguishes_failures() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let client = &mcp.oauth.flows.0.auth.form;
    let refused = refused_port();
    let url = format!("http://{}/mcp", refused.address);
    let failure = client.get(&url, "application/json").await.unwrap_err();
    assert!(matches!(failure, GetFailure::Transport(_)));
    let invalid = client.get("invalid", "text/plain").await.unwrap_err();
    assert!(matches!(invalid, GetFailure::Other(_)));
    let malformed = client.get(&url, "bad\nvalue").await.unwrap_err();
    assert!(matches!(malformed, GetFailure::Other(_)));
    let too_large = TransportError::BodyTooLarge { limit: 1 };
    let expected = GetFailure::Other(too_large.to_string());
    assert_eq!(fetch_error(&too_large), expected);
}

#[tokio::test(start_paused = true)]
async fn oauth_deadline_is_transport() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/timeout", listener.local_addr().unwrap());
    let mut config = empty_config();
    config.sections.routing_timeouts.global.explicitly_set = true;
    config.sections.routing_timeouts.global.seconds = 0.1_f64;
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let client = &mcp.oauth.flows.0.auth.form;
    assert_eq!(client.deadline, Duration::from_millis(100));
    let failure = client.get(&url, "application/json").await.unwrap_err();
    assert!(matches!(failure, GetFailure::Transport(_)));
}
