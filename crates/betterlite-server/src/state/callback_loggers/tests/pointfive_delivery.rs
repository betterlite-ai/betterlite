use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::RawRequest;
use betterlite_http_fixture::server::{Serving, record, serve};
use betterlite_logging::fields::status::LoggingStatus;
use betterlite_logging::otlp_normalize::decode_content_encoding;
use betterlite_test_ports::refused_port::RefusedPort;
use serde::Deserialize;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::config;
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::state::ServerState;
use crate::state::logging_wiring;

const LIVE_KEY: &str = "pf-live-key";
const PROMPT: &str = "Say hello.";
const MARKER: &str = "redacted-by-litellm";
const PRESIGN: &str = "POST /upload-url ";
const UPLOAD: &str = "PUT /upload ";
const WAIT: Duration = Duration::from_secs(60);
const BODY_LIMIT: usize = 1_000_000;
const COMPLETION: &str = r#"{"id":"chatcmpl-pointfive","object":"chat.completion","created":1700000000,"model":"gpt-4o-2024-08-06","choices":[{"index":0,"message":{"role":"assistant","content":"Hello!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

#[derive(Deserialize)]
struct UploadedMessage {
    content: String,
}

// the fields of one uploaded StandardLoggingPayload line these tests read
#[derive(Deserialize)]
struct Uploaded {
    status: LoggingStatus,
    messages: Vec<UploadedMessage>,
}

struct PointFiveApi {
    serving: Serving<Vec<RawRequest>>,
    // one permit per /upload-url answer, sent only once the test holds the response that record belongs to
    release: Sender<()>,
    uploads: Receiver<Vec<u8>>,
}

struct Booted {
    app: Router,
    state: Arc<ServerState>,
    tasks: TaskTracker,
}

impl Booted {
    // the server's shutdown order: the logging worker drains, the flush loops stop, then every owned task ends
    async fn close(self) {
        logging_wiring::Slot::wiring(&self.state)
            .unwrap()
            .pipeline
            .stop()
            .await;
        self.state.shared.shutdown.start_shutdown();
        self.tasks.close();
        timeout(WAIT, self.tasks.wait())
            .await
            .expect("the application's tasks ended");
        self.state.shared.http.drain(WAIT).await.unwrap();
    }
}

// runs on the recorder's own thread, outside any runtime, so it may block on the test's channels
fn api_answer(
    request: &RawRequest,
    address: SocketAddr,
    permits: &mut Receiver<()>,
    uploaded: &Sender<Vec<u8>>,
) -> Vec<u8> {
    let body = if request.line.starts_with(PRESIGN) {
        // a held answer keeps the upload from finishing, so a response that waited on it never arrives
        let _permit = permits.blocking_recv();
        format!(
            r#"{{"uploadUrl":"http://{address}/upload","objectKey":"litellm/batch.ndjson.gz"}}"#
        )
    } else {
        if request.line.starts_with(UPLOAD) {
            let _sent = uploaded.blocking_send(request.body.clone());
        }
        "{}".to_owned()
    };
    reply("200 OK", &[("content-type", "application/json")], &body)
}

// the PointFive api and the presigned upload on one recorder, which keeps the gzipped PUT bodies as bytes
fn pointfive_api() -> PointFiveApi {
    let (release, mut permits) = channel::<()>(2);
    let (uploaded, uploads) = channel::<Vec<u8>>(2);
    let serving = record(move |request: &RawRequest, address: SocketAddr| {
        api_answer(request, address, &mut permits, &uploaded)
    })
    .unwrap();
    PointFiveApi {
        serving,
        release,
        uploads,
    }
}

// a failure record queued while the success upload still runs waits for the periodic flush, so the interval is 1 s
fn config_text(upstream: SocketAddr, refused: SocketAddr, redaction: bool) -> String {
    format!(
        "model_list:\n  - model_name: pointfive-chat\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{upstream}/v1\n      api_key: sk-upstream\n  - model_name: pointfive-down\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{refused}/v1\n      api_key: sk-upstream\nrouter_settings:\n  num_retries: 0\nlitellm_settings:\n  callbacks: [pointfive]\n  pointfive_params:\n    batch_size: 1\n    flush_interval: 1\n  turn_off_message_logging: {redaction}\n  user_url_allowed_hosts: [\"127.0.0.1\"]\n"
    )
}

// application() over Shared whose live secrets alone hold the PointFive key and url, as the lifespan's LiveSecrets do
async fn booted(source: &str, api: SocketAddr) -> Booted {
    let loaded = config(source);
    let (executor, values) = executor_and_shared(&loaded, BTreeMap::new());
    values
        .live_secrets
        .environment
        .lock()
        .await
        .insert("POINTFIVE_API_KEY".to_owned(), LIVE_KEY.to_owned());
    values
        .live_secrets
        .environment
        .lock()
        .await
        .insert("POINTFIVE_API_URL".to_owned(), format!("http://{api}"));
    let tasks = TaskTracker::new();
    let (app, state) = application(&loaded, executor, Arc::new(values), &tasks)
        .await
        .unwrap();
    Booted { app, state, tasks }
}

async fn chat(app: &Router, model: &str) -> StatusCode {
    let body =
        format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"{PROMPT}"}}]}}"#);
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = timeout(WAIT, app.clone().oneshot(request))
        .await
        .expect("the response came back while its upload was held")
        .unwrap();
    let status = response.status();
    to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
    status
}

async fn uploaded_after_release(api: &mut PointFiveApi) -> Vec<u8> {
    api.release.send(()).await.unwrap();
    timeout(WAIT, api.uploads.recv())
        .await
        .expect("the record was uploaded")
        .expect("the recorder still runs")
}

fn records_in(body: &[u8]) -> Vec<Uploaded> {
    let document = decode_content_encoding(body, Some("gzip")).unwrap();
    str::from_utf8(&document)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn authorization(request: &RawRequest) -> Option<&str> {
    request.head.lines().find_map(|line| {
        let (name, value) = line.split_once(": ")?;
        name.eq_ignore_ascii_case("authorization").then_some(value)
    })
}

fn contents(records: &[Uploaded]) -> Vec<&str> {
    records
        .iter()
        .flat_map(|uploaded| uploaded.messages.iter())
        .map(|message| message.content.as_str())
        .collect()
}

// a success, then a provider failure, through the booted gateway: the api's presign requests and the uploaded records
async fn delivered(redaction: bool) -> (Vec<RawRequest>, Vec<Uploaded>) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        COMPLETION,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let refused = RefusedPort::bind().unwrap();
    let mut api = pointfive_api();
    let source = config_text(upstream.address, refused.address, redaction);
    let booted = booted(&source, api.serving.address).await;
    assert_eq!(chat(&booted.app, "pointfive-chat").await, StatusCode::OK);
    let success_upload = uploaded_after_release(&mut api).await;
    let failure = chat(&booted.app, "pointfive-down").await;
    assert!(!failure.is_success(), "{failure}");
    let failure_upload = uploaded_after_release(&mut api).await;
    booted.close().await;
    let provider_call = upstream.finish().unwrap();
    assert!(provider_call.line.starts_with("POST /v1/chat/completions "));
    let PointFiveApi {
        serving, release, ..
    } = api;
    // a presign past the two expected ones gets its answer instead of holding finish
    drop(release);
    let presigns = serving
        .finish()
        .unwrap()
        .into_iter()
        .filter(|request| request.line.starts_with(PRESIGN))
        .collect();
    let mut records = records_in(&success_upload);
    records.extend(records_in(&failure_upload));
    (presigns, records)
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_delivery_uploads_both_records_with_the_live_key() {
    let (presigns, records) = delivered(false).await;
    let bearer = format!("Bearer {LIVE_KEY}");
    let authorizations: Vec<Option<&str>> = presigns.iter().map(authorization).collect();
    assert_eq!(
        authorizations,
        [Some(bearer.as_str()), Some(bearer.as_str())]
    );
    let statuses: Vec<LoggingStatus> = records.iter().map(|uploaded| uploaded.status).collect();
    assert_eq!(statuses, [LoggingStatus::Success, LoggingStatus::Failure]);
    assert_eq!(contents(&records), [PROMPT, PROMPT]);
}

// an async failure reaches the callback unredacted, so PointFive's own record step redacts it (logger.py L201-L216)
#[tokio::test(flavor = "multi_thread")]
async fn pointfive_delivery_redacts_both_records() {
    let (presigns, records) = delivered(true).await;
    assert_eq!(presigns.len(), 2);
    let statuses: Vec<LoggingStatus> = records.iter().map(|uploaded| uploaded.status).collect();
    assert_eq!(statuses, [LoggingStatus::Success, LoggingStatus::Failure]);
    assert_eq!(contents(&records), [MARKER, MARKER]);
}
