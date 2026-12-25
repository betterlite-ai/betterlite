#![cfg(test)]

use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::{ACCEPT, AUTHORIZATION, HeaderName, LOCATION};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::get;
use betterlite_mcp::server_health::ports::{ProbeClient as _, ProbeError};
use betterlite_mcp::server_health::reachability::ACCEPT as PROBE_ACCEPT;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::ServerProbe;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::refused_port;

type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

const DEADLINE: Duration = Duration::from_secs(10);

async fn answer(State(seen): State<Seen>, uri: Uri, headers: HeaderMap) -> StatusCode {
    seen.lock().unwrap().push((uri.path().to_owned(), headers));
    match uri.path() {
        "/failing" => StatusCode::INTERNAL_SERVER_ERROR,
        "/locked" => StatusCode::UNAUTHORIZED,
        _ => StatusCode::OK,
    }
}

async fn moved(
    State(seen): State<Seen>,
    uri: Uri,
) -> (StatusCode, [(HeaderName, &'static str); 1]) {
    seen.lock()
        .unwrap()
        .push((uri.path().to_owned(), HeaderMap::new()));
    (StatusCode::FOUND, [(LOCATION, "/target")])
}

async fn upstream(tasks: &mut JoinSet<()>, seen: &Seen) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/mcp", get(answer))
        .route("/failing", get(answer))
        .route("/locked", get(answer))
        .route("/target", get(answer))
        .route("/moved", get(moved))
        .route("/silent", get(pending::<StatusCode>))
        .with_state(Arc::clone(seen));
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

fn probe() -> ServerProbe {
    ServerProbe {
        client: state_for(&empty_config()).shared.http.clone(),
    }
}

#[rstest]
#[case::ok("/mcp")]
#[case::server_error("/failing")]
#[case::unauthorized("/locked")]
#[tokio::test]
async fn any_status_is_reachable_over_a_get_with_the_accept_header_and_no_auth(#[case] path: &str) {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let base = upstream(&mut tasks, &seen).await;
    let outcome = probe()
        .get_stream_status(&format!("{base}{path}"), PROBE_ACCEPT, DEADLINE)
        .await;
    assert_eq!(outcome, Ok(()));
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let (received, headers) = &requests[0];
    assert_eq!(received, path);
    assert_eq!(headers[ACCEPT], PROBE_ACCEPT);
    assert!(headers.get(AUTHORIZATION).is_none());
}

#[tokio::test]
async fn a_redirect_is_reachable_and_never_followed() {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let base = upstream(&mut tasks, &seen).await;
    let outcome = probe()
        .get_stream_status(&format!("{base}/moved"), PROBE_ACCEPT, DEADLINE)
        .await;
    assert_eq!(outcome, Ok(()));
    let paths: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(path, _headers)| path.clone())
        .collect();
    assert_eq!(paths, ["/moved"]);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_never_answers_times_out() {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let base = upstream(&mut tasks, &seen).await;
    let outcome = probe()
        .get_stream_status(&format!("{base}/silent"), PROBE_ACCEPT, DEADLINE)
        .await;
    assert_eq!(outcome, Err(ProbeError::Timeout));
}

#[tokio::test]
async fn a_refused_connection_names_the_connect_error() {
    let refused = refused_port();
    let outcome = probe()
        .get_stream_status(
            &format!("http://{}/mcp", refused.address),
            PROBE_ACCEPT,
            DEADLINE,
        )
        .await;
    assert_eq!(outcome, Err(ProbeError::Failed("ConnectError".to_owned())));
}

#[tokio::test]
async fn a_url_the_client_cannot_send_is_a_local_protocol_error() {
    let outcome = probe()
        .get_stream_status("not a url", PROBE_ACCEPT, DEADLINE)
        .await;
    assert_eq!(
        outcome,
        Err(ProbeError::Failed("LocalProtocolError".to_owned()))
    );
}
