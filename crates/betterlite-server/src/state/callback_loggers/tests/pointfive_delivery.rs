use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::routing::{post, put};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use flate2::read::GzDecoder;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use crate::app::start;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::server::steps::stop_logging;
use crate::state::ServerState;

const KEY: &str = "pf-delivery-key";
const PROMPT: &str = "the pointfive secret prompt";
const ASKED: &str = r#"{"model":"pointfive-chat","messages":[{"role":"user","content":"the pointfive secret prompt"}]}"#;
const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"the pointfive secret answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const RATE_LIMITED: &str = r#"{"error":{"message":"Rate limit reached","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;
const REDACTED: &str = "redacted-by-litellm";
const PATIENCE: Duration = Duration::from_secs(20);
const BODY_LIMIT: usize = 0x0001_0000;

// PointFive's api and its object store on one address; each PUT waits at the gate until the test opens it
#[derive(Clone)]
struct Recorder {
    base: String,
    calls: Arc<Mutex<Vec<(String, String)>>>,
    objects: Arc<Mutex<Vec<String>>>,
    gate: Arc<Semaphore>,
}

impl Recorder {
    fn objects(&self) -> Vec<String> {
        self.objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

async fn api_call(State(recorder): State<Recorder>, uri: Uri, headers: HeaderMap) -> String {
    let authorization = headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    recorder
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((uri.path().to_owned(), authorization));
    format!(
        r#"{{"uploadUrl":"{}/object","objectKey":"objects/pointfive"}}"#,
        recorder.base
    )
}

async fn put_object(State(recorder): State<Recorder>, body: Bytes) -> StatusCode {
    recorder.gate.acquire().await.unwrap().forget();
    let mut text = String::new();
    GzDecoder::new(body.as_ref())
        .read_to_string(&mut text)
        .unwrap();
    recorder
        .objects
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(text);
    StatusCode::OK
}

async fn recording_server(servers: &mut JoinSet<()>) -> Recorder {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let recorder = Recorder {
        base: format!("http://{}", listener.local_addr().unwrap()),
        calls: Arc::default(),
        objects: Arc::default(),
        gate: Arc::new(Semaphore::new(0)),
    };
    let router = Router::new()
        .route("/api/{*path}", post(api_call))
        .route("/object", put(put_object))
        .with_state(recorder.clone());
    servers.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    recorder
}

// the key and url only in Shared.live_secrets' map, so the arm's init check and every flush read them there
async fn boot(upstream: &str, api_url: &str, extra: &str) -> (Router, Arc<ServerState>) {
    let yaml = format!(
        "model_list:\n  - model_name: pointfive-chat\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: sk-test\n      api_base: http://{upstream}/v1\nlitellm_settings:\n  callbacks: [pointfive]\n  pointfive_params:\n    batch_size: 1\n    flush_interval: 1\n{extra}general_settings:\n  user_url_allowed_hosts: [\"127.0.0.1\"]\nrouter_settings:\n  num_retries: 0\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(5)).unwrap();
    let values = shared(
        Arc::clone(&chat.model_cost),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let live = &values.live_secrets.environment;
    live.lock()
        .await
        .insert("POINTFIVE_API_KEY".to_owned(), KEY.to_owned());
    live.lock()
        .await
        .insert("POINTFIVE_API_URL".to_owned(), api_url.to_owned());
    let tasks = values.http.tracker.clone();
    let (app, state) = application(&config, chat, Arc::new(values), &tasks)
        .await
        .unwrap();
    start(&state).await.unwrap();
    (app, state)
}

// the response must come back while its upload still waits at the gate, and the upload lands once the gate opens
async fn exchange(app: &Router, recorder: &Recorder, status: StatusCode, uploaded: usize) {
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(ASKED))
        .unwrap();
    let answered = timeout(PATIENCE, async {
        let response = app.clone().oneshot(request).await.unwrap();
        let answered_status = response.status();
        to_bytes(response.into_body(), BODY_LIMIT).await.unwrap();
        answered_status
    })
    .await
    .expect("the response waited on the upload");
    assert_eq!(answered, status);
    assert_eq!(recorder.objects().len(), uploaded.saturating_sub(1));
    recorder.gate.add_permits(1);
    let landed = timeout(PATIENCE, async {
        while recorder.objects().len() < uploaded {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    landed.expect("the record reached the object store");
}

// a success and a provider failure, each uploaded after its response, then the application drained
async fn delivered(extra: &str, enable_redaction: bool) -> (Recorder, Vec<String>) {
    let mut servers = JoinSet::new();
    let recorder = recording_server(&mut servers).await;
    let json = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply("200 OK", &json, ANSWER),
        reply("429 Too Many Requests", &json, RATE_LIMITED),
    ])
    .unwrap();
    let api_url = format!("{}/api", recorder.base);
    let (app, state) = boot(&upstream.address.to_string(), &api_url, extra).await;
    exchange(&app, &recorder, StatusCode::OK, 1).await;
    if enable_redaction {
        state
            .shared
            .config_sync
            .runtime_overrides
            .set("turn_off_message_logging", JsonValue::Bool(true));
    }
    exchange(&app, &recorder, StatusCode::TOO_MANY_REQUESTS, 2).await;
    drop(app);
    let mut finished = JoinSet::new();
    finished.spawn_blocking(move || upstream.finish());
    let asked = timeout(PATIENCE, finished.join_next())
        .await
        .expect("the chat upstream fixture finishes")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(asked.len(), 2);
    drain_tasks(&state).await;
    timeout(PATIENCE, stop_logging(&state))
        .await
        .unwrap()
        .unwrap();
    servers.shutdown().await;
    let objects = recorder.objects();
    (recorder, objects)
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_delivery_uploads_both_records_with_the_live_key() {
    let (recorder, objects) = delivered("", false).await;
    let [success, failure] = objects.as_slice() else {
        panic!("one upload per record, got {objects:?}");
    };
    assert!(success.contains(r#""status":"success""#), "{success}");
    assert!(success.contains(PROMPT), "{success}");
    assert!(failure.contains(r#""status":"failure""#), "{failure}");
    assert!(failure.contains(PROMPT), "{failure}");
    let calls = recorder.calls();
    let presigned: Vec<&(String, String)> = calls
        .iter()
        .filter(|(path, _)| path == "/api/upload-url")
        .collect();
    assert_eq!(presigned.len(), 2, "{calls:?}");
    let bearer = format!("Bearer {KEY}");
    assert!(
        calls
            .iter()
            .all(|(_, authorization)| *authorization == bearer),
        "{calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_delivery_redacts_both_records() {
    let (_recorder, objects) = delivered("  turn_off_message_logging: true\n", false).await;
    let [success, failure] = objects.as_slice() else {
        panic!("one upload per record, got {objects:?}");
    };
    assert!(!success.contains(PROMPT), "{success}");
    assert!(success.contains(REDACTED), "{success}");
    assert!(
        !success.contains("the pointfive secret answer"),
        "{success}"
    );
    assert!(!failure.contains(PROMPT), "{failure}");
    assert!(failure.contains(REDACTED), "{failure}");
    assert!(failure.contains(r#""status":"failure""#), "{failure}");
}

#[tokio::test(flavor = "multi_thread")]
async fn pointfive_delivery_redacts_a_failure_after_a_live_update() {
    let (_recorder, objects) = delivered("", true).await;
    let [success, failure] = objects.as_slice() else {
        panic!("one upload per record, got {objects:?}");
    };
    assert!(success.contains(PROMPT), "{success}");
    assert!(failure.contains(r#""status":"failure""#), "{failure}");
    assert!(failure.contains(REDACTED), "{failure}");
    assert!(!failure.contains(PROMPT), "{failure}");
}
