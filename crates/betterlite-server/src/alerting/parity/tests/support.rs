use std::io::{Result as IoResult, Write};
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tracing::{Level, Subscriber};
use tracing_subscriber::fmt::MakeWriter;

use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingUpdate};

const FIXTURE_WAIT: Duration = Duration::from_secs(5_u64);
// a held provider reply outlasts every wait a test makes for it, and answers 504 if nobody releases it
const HOLD_WAIT: Duration = Duration::from_secs(15_u64);
const MAX_WEBHOOK_BODY: usize = 1_048_576_usize;

#[derive(Debug)]
pub(super) struct Captured {
    pub(super) path: String,
    pub(super) content_type: Option<String>,
    pub(super) text: String,
    pub(super) body: Vec<u8>,
}

#[derive(Deserialize)]
struct SlackText {
    text: String,
}

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<Captured>>>);

// the answer every request gets, so one fixture stands for a Slack webhook or a provider
#[derive(Clone)]
struct Script {
    seen: Seen,
    status: StatusCode,
    reply: &'static str,
    // a provider call that stays open until the test or finish opens the gate
    gate: Option<watch::Receiver<bool>>,
}

// false when nobody opened the gate within HOLD_WAIT
async fn released(gate: &watch::Receiver<bool>) -> bool {
    let mut opened = gate.clone();
    timeout(HOLD_WAIT, opened.wait_for(|open| *open))
        .await
        .is_ok_and(|waited| waited.is_ok())
}

// a local HTTP peer: it keeps every request and answers with its script
async fn record(State(script): State<Script>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_WEBHOOK_BODY).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let text = match serde_json::from_slice::<SlackText>(&bytes) {
        Ok(slack) => slack.text,
        Err(error) => format!("the webhook body is not Slack JSON: {error}"),
    };
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    script
        .seen
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Captured {
            path: parts.uri.path().to_owned(),
            content_type,
            text,
            body: bytes.to_vec(),
        });
    if let Some(gate) = &script.gate
        && !released(gate).await
    {
        return StatusCode::GATEWAY_TIMEOUT.into_response();
    }
    (
        script.status,
        [(CONTENT_TYPE, "application/json")],
        script.reply,
    )
        .into_response()
}

pub(super) struct Webhook {
    pub(super) base: String,
    seen: Seen,
    stop: oneshot::Sender<()>,
    tasks: TaskTracker,
    gate: Option<Arc<watch::Sender<bool>>>,
}

impl Webhook {
    pub(super) async fn start() -> Self {
        Self::answering(StatusCode::OK, "{}").await
    }

    pub(super) async fn answering(status: StatusCode, reply: &'static str) -> Self {
        Self::scripted(status, reply, None).await
    }

    // every reply waits until the returned gate is set to true
    pub(super) async fn holding(reply: &'static str) -> (Self, Arc<watch::Sender<bool>>) {
        let gate = Arc::new(watch::Sender::new(false));
        let held = Self::scripted(StatusCode::OK, reply, Some(Arc::clone(&gate))).await;
        (held, gate)
    }

    async fn scripted(
        status: StatusCode,
        reply: &'static str,
        gate: Option<Arc<watch::Sender<bool>>>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Seen::default();
        let app = Router::new().fallback(record).with_state(Script {
            seen: seen.clone(),
            status,
            reply,
            gate: gate.as_ref().map(|sender| sender.subscribe()),
        });
        let (stop, stopped) = oneshot::channel::<()>();
        let tasks = TaskTracker::new();
        let _server = tasks.spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    stopped.await.unwrap_or_default();
                })
                .await
        });
        Self {
            base,
            seen,
            stop,
            tasks,
            gate,
        }
    }

    // the runtime's own flush timer may hold a batch in flight, so the capture waits for the expected count
    pub(super) async fn arrived(&self, expected: usize) -> bool {
        polled(move || async move { (self.count() >= expected).then_some(()) })
            .await
            .is_some()
    }

    pub(super) fn count(&self) -> usize {
        self.seen
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(super) async fn finish(self, expected: usize) -> Vec<Captured> {
        let arrived = self.arrived(expected).await;
        let Self {
            seen,
            stop,
            tasks,
            gate,
            ..
        } = self;
        // a request still held would keep the graceful stop waiting
        if let Some(held) = gate {
            let _was_open = held.send_replace(true);
        }
        stop.send(()).unwrap();
        assert!(tasks.close());
        timeout(FIXTURE_WAIT, tasks.wait()).await.unwrap();
        assert!(arrived, "the fixture saw fewer requests than expected");
        mem::take(&mut *seen.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

// a tracing writer the test reads back as plain text
#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    pub(super) fn subscriber(&self, level: Level) -> impl Subscriber + Send + Sync + use<> {
        tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(self.clone())
            .finish()
    }

    pub(super) fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the server's loggers and flushes run after the call that started them, so a test reads their effect once it shows, or gets None
pub(super) async fn polled<Value, Read, Reading>(read: Read) -> Option<Value>
where
    Read: Fn() -> Reading,
    Reading: Future<Output = Option<Value>>,
{
    timeout(FIXTURE_WAIT, async {
        loop {
            if let Some(value) = read().await {
                return value;
            }
            sleep(Duration::from_millis(10_u64)).await;
        }
    })
    .await
    .ok()
}

// one round of the periodic flush: whatever the runtime's queue holds now is posted before this returns
pub(super) async fn flush(logging: &ProxyLogging) {
    let delivery = logging.slack_alerting().snapshot().delivery;
    let _report = delivery.async_send_batch().await;
}

// a config reload that changes general_settings.alerting_threshold alone
pub(super) fn reload_threshold(logging: &ProxyLogging, seconds: f64) {
    let reload = ProxyLoggingUpdate {
        alerting: None,
        alerting_threshold: Some(seconds),
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(logging, reload).unwrap();
}

// Slack on, the given types active and the routed types sent to one fixture URL, as a config reload sets them
pub(super) fn route_alerts(
    logging: &ProxyLogging,
    alert_types: Vec<AlertType>,
    routed: &[AlertType],
    url: &str,
) {
    let urls = routed
        .iter()
        .map(|alert_type| (*alert_type, RawWebhookUrl::Single(url.to_owned())))
        .collect();
    let update = ProxyLoggingUpdate {
        alerting: Some(vec![AlertDestination::Slack]),
        alerting_threshold: None,
        alert_types: Some(alert_types),
        alerting_args: None,
        alert_to_webhook_url: Some(urls),
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(logging, update).unwrap();
}
