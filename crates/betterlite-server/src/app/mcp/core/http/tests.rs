#![cfg(test)]

use std::future::pending;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::response::Redirect;
use axum::routing::get;
use betterlite_db::managed_resource_rows::mcp::McpStatus;
use betterlite_mcp::server_health::check::ServerHealthChecks as _;
use betterlite_mcp::server_health::ports::{ProbeClient as _, ProbeError};
use betterlite_mcp::server_health::reachability::ACCEPT as PROBE_ACCEPT;
use futures_util::stream;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{HeaderMap, Method, StatusCode, Uri};
use tokio::net::TcpListener;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{Instant, advance};

use super::HttpProbe;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::refused_port;

const MEDIA: &str = "application/json, text/event-stream";
const LIMIT: Duration = Duration::from_secs(3);

async fn serve(tasks: &mut JoinSet<()>, router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

#[tokio::test]
async fn get_sends_only_the_given_accept_and_finishes_before_the_body() {
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let route = get(move |method: Method, headers: HeaderMap| async move {
        *record.lock().unwrap() = Some((method, headers));
        Body::from_stream(stream::pending::<Result<Bytes, io::Error>>())
    });
    let mut tasks = JoinSet::new();
    let url = serve(&mut tasks, Router::new().route("/", route)).await;
    let probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    probe.get_stream_status(&url, MEDIA, LIMIT).await.unwrap();
    let (method, headers) = seen.lock().unwrap().take().unwrap();
    assert_eq!(method, Method::GET);
    assert_eq!(headers[ACCEPT], MEDIA);
    assert!(!headers.contains_key(AUTHORIZATION));
}

#[tokio::test]
async fn a_redirect_is_reachable_without_a_second_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let route = get(move |uri: Uri| async move {
        record.lock().unwrap().push(uri);
        Redirect::temporary("/next")
    });
    let mut tasks = JoinSet::new();
    let url = serve(
        &mut tasks,
        Router::new()
            .route("/", route.clone())
            .route("/next", route),
    )
    .await;
    let probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    probe.get_stream_status(&url, MEDIA, LIMIT).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), [Uri::from_static("/")]);
}

#[tokio::test(start_paused = true)]
async fn timeout_uses_the_probe_deadline() {
    let mut tasks = JoinSet::new();
    let router = Router::new().route("/", get(pending::<()>));
    let url = serve(&mut tasks, router).await;
    let probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    let mut calls = JoinSet::new();
    let started = Instant::now();
    calls.spawn(async move { probe.get_stream_status(&url, MEDIA, LIMIT).await });
    yield_now().await;
    advance(Duration::from_millis(2999)).await;
    assert!(calls.try_join_next().is_none());
    advance(Duration::from_millis(1)).await;
    assert_eq!(
        calls.join_next().await.unwrap().unwrap(),
        Err(ProbeError::Timeout)
    );
    assert_eq!(started.elapsed(), LIMIT);
}

#[tokio::test]
async fn failures_name_the_kind_without_the_url() {
    let refused = refused_port();
    let url = format!("http://{}/?secret=hidden", refused.address);
    let probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    assert_eq!(
        probe.get_stream_status(&url, MEDIA, LIMIT).await,
        Err(ProbeError::Failed("ConnectError".to_owned()))
    );
    assert_eq!(
        probe
            .get_stream_status("https://user:pass@example.org", MEDIA, LIMIT)
            .await,
        Err(ProbeError::Failed("InvalidURL".to_owned()))
    );
}

#[tokio::test]
async fn neither_component_of_userinfo_may_supply_auth() {
    let probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    let refused = refused_port();
    let user = format!("http://user@{}", refused.address);
    let password = format!("http://:password@{}", refused.address);
    let invalid = Err(ProbeError::Failed("InvalidURL".to_owned()));
    assert_eq!(probe.get_stream_status(&user, MEDIA, LIMIT).await, invalid);
    assert_eq!(
        probe.get_stream_status(&password, MEDIA, LIMIT).await,
        invalid
    );
    assert_eq!(
        probe.get_stream_status("bad url", MEDIA, LIMIT).await,
        invalid
    );
    assert_eq!(
        probe
            .get_stream_status("http://localhost/", "bad\naccept", LIMIT)
            .await,
        Err(ProbeError::Failed("InvalidHeader".to_owned()))
    );
}

#[tokio::test]
async fn health_probes_a_loaded_protected_server_without_credentials() {
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let route = get(move |headers: HeaderMap| async move {
        *record.lock().unwrap() = Some(headers);
        StatusCode::UNAUTHORIZED
    });
    let mut tasks = JoinSet::new();
    let url = serve(&mut tasks, Router::new().route("/", route)).await;
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let servers = serde_json::from_str(&format!(
        r#"{{"docs":{{"server_id":"docs","url":"{url}","transport":"http","auth_type":"bearer_token","static_headers":{{"Authorization":"private"}}}}}}"#
    )).unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let row = mcp.core.health.check_server("docs").await;
    assert_eq!(row.status, Some(McpStatus::Reachable));
    let headers = seen.lock().unwrap().take().unwrap();
    assert_eq!(headers[ACCEPT], PROBE_ACCEPT);
    assert!(!headers.contains_key(AUTHORIZATION));
}

#[tokio::test]
async fn response_headers_still_obey_the_shared_limit() {
    let mut tasks = JoinSet::new();
    let url = serve(&mut tasks, Router::new().route("/", get(async || "ok"))).await;
    let mut probe = HttpProbe(state_for(&empty_config()).shared.http.clone());
    probe.0.limits.header_bytes = 1;
    assert_eq!(
        probe.get_stream_status(&url, MEDIA, LIMIT).await,
        Err(ProbeError::Failed("RemoteProtocolError".to_owned()))
    );
    probe.0.tracker.close();
    assert_eq!(
        probe.get_stream_status(&url, MEDIA, LIMIT).await,
        Err(ProbeError::Failed("RequestError".to_owned()))
    );
}
