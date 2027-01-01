use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_server_management::model_alerts::ModelAlertSender;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::error::AlertRuntimeError;
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingUpdate};

const FIXTURE_WAIT: Duration = Duration::from_secs(5_u64);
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
}

impl Webhook {
    pub(super) async fn start() -> Self {
        Self::answering(StatusCode::OK, "{}").await
    }

    pub(super) async fn answering(status: StatusCode, reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Seen::default();
        let app = Router::new().fallback(record).with_state(Script {
            seen: seen.clone(),
            status,
            reply,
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
        }
    }

    // the runtime's own flush timer may hold a batch in flight, so the capture waits for the expected count
    pub(super) async fn finish(self, expected: usize) -> Vec<Captured> {
        let Self {
            seen, stop, tasks, ..
        } = self;
        let arrived = timeout(FIXTURE_WAIT, async {
            loop {
                let count = seen.0.lock().unwrap_or_else(PoisonError::into_inner).len();
                if count >= expected {
                    break;
                }
                sleep(Duration::from_millis(10_u64)).await;
            }
        })
        .await;
        stop.send(()).unwrap();
        assert!(tasks.close());
        timeout(FIXTURE_WAIT, tasks.wait()).await.unwrap();
        arrived.unwrap();
        mem::take(&mut *seen.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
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

// B4030's producer over SlackAlerting.send_alert on the server's runtime; no production route hands it this sender yet
pub(super) struct RuntimeSender {
    pub(super) runtime: Arc<AlertRuntime>,
}

#[async_trait]
impl ModelAlertSender for RuntimeSender {
    type Error = AlertRuntimeError<TransportError>;

    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), Self::Error> {
        self.runtime.send_alert(alert).await
    }
}
