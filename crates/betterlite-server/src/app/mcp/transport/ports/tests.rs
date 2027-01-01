#![cfg(test)]

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, OriginalUri},
    routing::post,
};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::capabilities::versions::{HANDSHAKE_VERSIONS, SpecVersion};
use betterlite_server_base::middleware::request_root_paths::RequestRootPath;
use betterlite_server_mcp::mcp::auth_challenge::ChallengePorts as _;
use betterlite_server_mcp::mcp::auth_challenge::preemptive::{
    PreemptiveInput, preemptive_challenge,
};
use betterlite_server_mcp::mcp::auth_challenge::probe::check_passthrough_auth;
use betterlite_server_mcp::mcp::auth_challenge::{RequestScope, RequestView};
use betterlite_server_mcp::mcp::transport_handler::{
    AdmitRequest, McpForwardScope, TransportPorts as _,
};
use betterlite_server_mcp::mcp_path_routes::lookups::McpPathLookups as _;
use betterlite_test_ports::refused_port::RefusedPort;
use http::{HeaderMap, Request, StatusCode, header};
use rstest::rstest;
use secrecy::SecretString;
use std::net::SocketAddr;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{net::TcpListener, task::JoinSet};

use super::ProdPorts;
use crate::app::mcp::{
    mount_public,
    state::McpState,
    transport::{challenge::probe_post, tests::install},
};
use crate::app::tests::master_key_config;
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::state::ServerState;

#[tokio::test]
async fn probe_preserves_challenge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/mcp",
        post(|headers: HeaderMap, body: Bytes| async move {
            assert_eq!(headers[header::AUTHORIZATION], "Bearer test");
            assert_eq!(
                headers[header::ACCEPT],
                "application/json, text/event-stream"
            );
            assert!(str::from_utf8(&body).unwrap().contains("initialize"));
            (
                StatusCode::UNAUTHORIZED,
                [
                    (header::WWW_AUTHENTICATE, "Bearer realm=test"),
                    (header::CONNECTION, "close"),
                ],
            )
        }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state = state_in(&empty_config(), BTreeMap::new());
    let ports = ProdPorts::new(&state, Arc::default());
    let token = SecretString::from("Bearer test");
    let answer = ports.probe(&url, &token, Duration::from_secs(5)).await;
    assert_eq!(answer.status, 401);
    assert_eq!(
        answer.www_authenticate.as_deref(),
        Some("Bearer realm=test")
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn refused_probe_answers_ok() {
    let state = state_for(&empty_config());
    let ports = ProdPorts::new(&state, Arc::default());
    let refused = RefusedPort::bind().unwrap();
    let unavailable = format!("http://{}/mcp", refused.address);
    let token = SecretString::from("Bearer test");
    let failed = ports
        .probe(&unavailable, &token, Duration::from_secs(5))
        .await;
    assert_eq!(failed.status, 200);
    assert_eq!(failed.www_authenticate, None);
}

#[tokio::test]
async fn origins_and_request_facts() {
    let state = state_in(
        &empty_config(),
        BTreeMap::from([(
            "LITELLM_CORS_ORIGINS".to_owned(),
            "https://ui.example".to_owned(),
        )]),
    );
    let ports = ProdPorts::new(&state, Arc::default());
    assert_eq!(ports.cors_origins(), ["https://ui.example"]);
    let (http_parts, ()) = Request::get("/mcp/test?query=1")
        .header("host", "real.example")
        .header("x-forwarded-host", "forged.example")
        .body(())
        .unwrap()
        .into_parts();
    let facts = ports.request_facts(&http_parts);
    assert_eq!(facts.base_url, "http://real.example");
    assert_eq!(facts.route_path, "/mcp/test");
}

#[tokio::test]
async fn facts_strip_the_prefix_once() {
    let state = state_for(&empty_config());
    let ports = ProdPorts::new(&state, Arc::default());
    let original = OriginalUri("/mcp/mcp/test".parse().unwrap());
    let (http_parts, ()) = Request::get("/mcp/test")
        .extension(original)
        .extension(RequestRootPath("/mcp".to_owned()))
        .body(())
        .unwrap()
        .into_parts();
    let facts = ports.request_facts(&http_parts);
    assert_eq!(facts.route_path, "/mcp/test");
    assert_eq!(facts.root_path, "");
    assert_eq!(facts.effective_root_path, "/mcp");
}

#[rstest]
#[case::username("https://user@host.example/mcp")]
#[case::password("https://:password@host.example/mcp")]
#[case::malformed("invalid")]
fn rejects_url_credentials(#[case] url: &str) {
    let token = SecretString::from("Bearer test");
    assert!(probe_post(url, &token, Duration::from_secs(5)).is_none());
    let post = probe_post("https://host.example/mcp", &token, Duration::from_secs(5)).unwrap();
    assert_eq!(post.deadline, Duration::from_secs(5));
}

#[tokio::test]
async fn path_lookup_policy() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let tools = ports.tools().unwrap();
    install(&state).await;
    assert!(tools.server_by_name("test_srv", None).await);
    assert!(!tools.server_by_name("unknown", None).await);
    assert_eq!(
        tools.servers_from_access_groups(&["team".to_owned()]).await,
        ["inventory"]
    );
    assert!(
        tools
            .servers_from_access_groups(&["missing".to_owned()])
            .await
            .is_empty()
    );
    let lifetime = tools.management_object_ttl();
    assert_eq!(
        lifetime.to_bits(),
        state.shared.auth_cache.management_object_ttl().to_bits()
    );
    let key = "mcp_access_group:team";
    assert_eq!(tools.cached_access_group(key).await, None);
    tools.store_access_group(key, true, lifetime).await;
    assert_eq!(tools.cached_access_group(key).await, Some(true));
    tools.store_access_group(key, false, lifetime).await;
    assert_eq!(tools.cached_access_group(key).await, Some(false));
    let address = SocketAddr::from(([192, 0, 2, 71], 443));
    let (http_parts, ()) = Request::get("/team/mcp")
        .extension(ConnectInfo(address))
        .header("x-forwarded-for", "203.0.113.8")
        .body(())
        .unwrap()
        .into_parts();
    assert_eq!(tools.client_ip(&http_parts).as_deref(), Some("192.0.2.71"));
    assert_eq!(ports.client_ip(&http_parts).as_deref(), Some("192.0.2.71"));
    drop(app);
}

#[rstest]
#[case::trusted(Some("10.0.0.7:443"), Some("198.51.100.8"), "https://gateway.test")]
#[case::untrusted(Some("192.0.2.7:443"), Some("192.0.2.7"), "http://local.test")]
#[case::missing(None, None, "http://local.test")]
#[tokio::test]
async fn forwarded_mcp_requests(
    #[case] peer: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] origin: &str,
) {
    let mut config = master_key_config();
    let network = &mut config.sections.trusted_network;
    network.use_x_forwarded_for = true;
    network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    network.mcp_xff_num_trusted_hops = Some(2);
    let state = state_for(&config);
    let _app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let tools = ports.tools().unwrap();
    let mut request = Request::get("/team/mcp")
        .header(header::HOST, "local.test")
        .header("x-forwarded-host", "gateway.test")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-for", "127.0.0.1, 198.51.100.8, 10.0.0.2");
    if let Some(address) = peer {
        request = request.extension(ConnectInfo(address.parse::<SocketAddr>().unwrap()));
    }
    let (parts, ()) = request.body(()).unwrap().into_parts();
    assert_eq!(tools.client_ip(&parts).as_deref(), expected);
    assert_eq!(ports.client_ip(&parts).as_deref(), expected);
    assert_eq!(ports.request_facts(&parts).base_url, origin);
}

#[tokio::test]
async fn version_policy() {
    let state = state_for(&empty_config());
    let ports = ProdPorts::new(&state, Arc::default());
    assert_eq!(ports.configured_versions(), HANDSHAKE_VERSIONS);
    let config = &state.shared.general_settings.state.config;
    let changes = serde_json::from_str(r#"{"mcp_advertised_versions":["2025-06-18"]}"#).unwrap();
    config.lock().await.general_settings.load_yaml(changes);
    assert_eq!(ports.configured_versions(), [SpecVersion::Jun2025]);
    let guard = config.lock().await;
    assert_eq!(ports.configured_versions(), HANDSHAKE_VERSIONS);
    drop(guard);
}

#[rstest]
#[case::empty(r#"{"mcp_advertised_versions":[]}"#)]
#[case::wrong_type(r#"{"mcp_advertised_versions":42}"#)]
#[tokio::test]
async fn invalid_version(#[case] invalid: &str) {
    let state = state_for(&empty_config());
    let ports = ProdPorts::new(&state, Arc::default());
    let config = &state.shared.general_settings.state.config;
    let values = serde_json::from_str(invalid).unwrap();
    config.lock().await.general_settings.load_yaml(values);
    assert!(ports.configured_versions().is_empty());
}

async fn discover(state: &ServerState, ports: &ProdPorts) -> MCPServer {
    install(state).await;
    let server = ports
        .server_by_name("test_srv", None)
        .await
        .unwrap()
        .unwrap();
    ports.ensure_discovered(server).await.unwrap()
}

fn preflight_input(headers: &HeaderMap) -> PreemptiveInput<'_> {
    PreemptiveInput {
        view: RequestView {
            base_url: "https://gateway.example/gateway",
            route_path: "/mcp/test_srv",
            root_path: "",
            effective_root_path: "/gateway",
            headers,
        },
        scope: RequestScope {
            auth: None,
            mcp_servers: None,
            client_ip: None,
        },
        oauth2_headers: None,
        server_auth_headers: None,
        allowed_server_ids: None,
        raw_headers: None,
    }
}

#[tokio::test]
async fn challenge_ports() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let discovered = discover(&state, &ports).await;
    assert_eq!(discovered.fields.server_id, "inventory");
    assert!(!ports.has_user_oauth_token(&discovered, None).await.unwrap());
    let headers = HeaderMap::new();
    let input = preflight_input(&headers);
    ports
        .preflight_token_exchange(&discovered, &input)
        .await
        .unwrap();
    let challenge = ports
        .token_exchange_challenge(&discovered, "/gateway")
        .await;
    assert_eq!(challenge.status, 401);
    assert!(challenge.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("www-authenticate") && value.contains("resource_metadata")
    }));
    drop(app);
}

#[tokio::test]
async fn challenge_ports_without_backend() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let discovered = discover(&state, &ports).await;
    let headers = HeaderMap::new();
    let input = preflight_input(&headers);
    let warming = ports.cache_instructions(&discovered);
    drop(app);
    assert_eq!(warming.await.unwrap_err().status, 503);
    let failed = ports
        .has_user_oauth_token(&discovered, None)
        .await
        .unwrap_err();
    assert_eq!(failed.status, 503);
    assert_eq!(
        ports
            .preflight_token_exchange(&discovered, &input)
            .await
            .unwrap_err()
            .status,
        503
    );
}

#[tokio::test]
async fn unavailable_scope_backend() {
    let state = state_for(&master_key_config());
    let ports = ProdPorts::new(&state, Arc::default());
    let scope = RequestScope {
        auth: None,
        mcp_servers: None,
        client_ip: None,
    };
    let lookup = ports.allowed_servers(&scope).await.unwrap_err();
    let initialize = ports
        .refuse_empty_initialize(&[], &scope)
        .await
        .unwrap_err();
    assert_eq!(lookup.status, 503);
    assert_eq!(initialize, lookup);
}

#[tokio::test]
async fn empty_initialize() {
    let state = state_for(&master_key_config());
    let _app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let key = constructed_identity(Some(&SecretString::from("sk-key")), None, None).unwrap();
    let names = ["unknown".to_owned()];
    let mut scope = RequestScope {
        auth: Some(&key),
        mcp_servers: Some(&names),
        client_ip: None,
    };
    let denied = ports
        .refuse_empty_initialize(&[], &scope)
        .await
        .unwrap_err();
    assert_eq!(denied.status, 403);
    assert!(denied.detail.to_string().contains("unknown"));
    scope.mcp_servers = None;
    let aggregate = ports
        .refuse_empty_initialize(&[], &scope)
        .await
        .unwrap_err();
    assert!(
        aggregate
            .detail
            .to_string()
            .contains("no MCP servers granted")
    );
    scope.auth = None;
    ports.refuse_empty_initialize(&[], &scope).await.unwrap();
}

fn future_size<Make, Fut>(_make: &Make) -> usize
where
    Make: FnOnce() -> Fut,
    Fut: Future,
{
    size_of::<Fut>()
}

// clippy's large_futures threshold: debug builds overflowed the test stack on bigger transport futures
fn assert_small(sizes: &[(&str, usize)]) {
    let oversized = sizes.iter().any(|(_, size)| *size > 0x4000);
    assert!(!oversized, "{sizes:?}");
}

#[tokio::test]
async fn transport_futures_stay_small() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let shared = McpState::shared(&state);
    let ports = ProdPorts::new(&state, Arc::clone(&shared.backend));
    let headers = HeaderMap::new();
    let input = preflight_input(&headers);
    let (http_parts, ()) = Request::post("/mcp/").body(()).unwrap().into_parts();
    let transport = &shared.transport;
    let request = || Request::new(Body::empty());
    let admit = AdmitRequest {
        parts: &http_parts,
        route: "/mcp/",
    };
    assert_small(&[
        (
            "handle",
            future_size(&|| transport.handle(request(), "/mcp/", None, McpForwardScope::None)),
        ),
        (
            "handle_sse",
            future_size(&|| transport.handle_sse(request())),
        ),
        ("admit", future_size(&|| ports.admit(admit))),
        (
            "preemptive",
            future_size(&|| preemptive_challenge(&ports, &input)),
        ),
        (
            "passthrough",
            future_size(&|| check_passthrough_auth(&ports, &input.view, &input.scope)),
        ),
    ]);
    drop(app);
}

#[tokio::test]
async fn port_futures_stay_small() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let server = discover(&state, &ports).await;
    let headers = HeaderMap::new();
    let input = preflight_input(&headers);
    let token = SecretString::from("Bearer test");
    let url = "https://host.example/mcp";
    let wait = Duration::from_secs(5);
    assert_small(&[
        (
            "allowed",
            future_size(&|| ports.allowed_servers(&input.scope)),
        ),
        (
            "discovered",
            future_size(&|| ports.ensure_discovered(server.clone())),
        ),
        (
            "token",
            future_size(&|| ports.has_user_oauth_token(&server, None)),
        ),
        (
            "preflight",
            future_size(&|| ports.preflight_token_exchange(&server, &input)),
        ),
        ("probe", future_size(&|| ports.probe(url, &token, wait))),
        ("toolset", future_size(&|| ports.toolset_server_ids("id"))),
    ]);
    drop(app);
}
