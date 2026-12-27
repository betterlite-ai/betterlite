#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use axum::{Extension, Router};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::search::records::SearchResponse;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use serde::Deserialize;

use super::{SEARCH_HEADERS, SEARCH_REPLY, install_tools, mounted, search_tool, send};
use crate::app::admin::search_usage::mount_search_usage;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{empty_config, executor_and_shared};
use crate::state::ServerState;

const KEY: &str = "TAVILY_API_KEY";

fn tavily_state(reader: &Arc<RecordingReader>) -> Arc<ServerState> {
    let config = empty_config();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.live_secrets = live_with_reader(
        Arc::clone(reader),
        Some(vec![KEY.to_owned()]),
        Arc::default(),
    );
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

async fn check_request(
    state: &ServerState,
    app: Router,
    path: &str,
    body: &str,
    expected: &str,
) -> Bytes {
    let mock = serve(
        reply("200 OK", &SEARCH_HEADERS, SEARCH_REPLY),
        Duration::ZERO,
    )
    .unwrap();
    state.shared.live_secrets.environment.lock().await.insert(
        "TAVILY_API_BASE".to_owned(),
        format!("http://{}", mock.address),
    );
    let (status, bytes) = send(app, path, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /search HTTP/1.1");
    let tokens: Vec<_> = sent
        .head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim())
        .collect();
    assert_eq!(tokens, [expected]);
    bytes
}

#[tokio::test]
async fn live_search_rotates_tool_key() {
    let reader = Arc::new(RecordingReader::default());
    let state = tavily_state(&reader);
    install_tools(&state, vec![search_tool("vault-tavily")]);
    let app = mounted(&state, master_caller());
    let path = "/v1/search/vault-tavily";
    let body = r#"{"query":"betterlite"}"#;
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "vault-tavily-key".to_owned());
    let first = check_request(&state, app.clone(), path, body, "Bearer vault-tavily-key").await;
    let result: SearchResponse = serde_json::from_slice(&first).unwrap();
    assert_eq!(result.results.first().unwrap().snippet, "Found");
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "rotated-key".to_owned());
    let second = check_request(&state, app, path, body, "Bearer rotated-key").await;
    assert_eq!(second, first);
    assert_eq!(*reader.reads.lock().unwrap(), [KEY, KEY]);
}

#[derive(Deserialize)]
struct Connection {
    status: String,
    test_query: String,
    results_count: usize,
}

#[tokio::test]
async fn live_search_connection_test() {
    let reader = Arc::new(RecordingReader::default());
    let state = tavily_state(&reader);
    let app = mount_search_usage(Router::new(), &state).layer(Extension(master_caller()));
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "connection-key".to_owned());
    let response = check_request(
        &state,
        app,
        "/search_tools/test_connection",
        r#"{"litellm_params":{"search_provider":"tavily"}}"#,
        "Bearer connection-key",
    )
    .await;
    let connection: Connection = serde_json::from_slice(&response).unwrap();
    assert_eq!(connection.status, "success");
    assert_eq!(connection.test_query, "test");
    assert_eq!(connection.results_count, 1);
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
}
