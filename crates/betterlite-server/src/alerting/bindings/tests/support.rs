use std::collections::BTreeMap;
use std::io::{Result as IoResult, Write};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::RawWebhookUrl;
use betterlite_config::types::Config;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::fields::payload::records::ErrorInformation;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use tokio::task::yield_now;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::app::tests::started_state;
use crate::failure_hook::alerts::ProxyAlerts;
use crate::proxy_logging::state::alerts::AlertLoggers;
use crate::proxy_logging::state::values::update_values;
use crate::proxy_logging::state::{ProxyLogging, ProxyLoggingUpdate};
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::state_for;
use crate::state::ServerState;

pub(super) const WEBHOOK_URL: &str = "http://webhook.test/alerts";
pub(super) const DEPLOYMENT_ID: &str = "deployment-1";

const MODEL_LIST: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://outage.example/v1
    model_info:
      id: deployment-1
";

fn config(yaml: &str, environment: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(yaml).unwrap()
}

// B8610's test state over a config with one deployment, its router installed as the lifespan would
pub(super) fn state_from(extra_yaml: &str, environment: &[(&str, &str)]) -> Arc<ServerState> {
    let loaded = config(&format!("{MODEL_LIST}{extra_yaml}"), environment);
    let state = state_for(&loaded);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    state
}

pub(super) fn state_with(extra_yaml: &str) -> Arc<ServerState> {
    state_from(extra_yaml, &[])
}

// built through application(), so callbacks::start finds the limiter and the builtin hooks it registers
pub(super) async fn started_with(extra_yaml: &str) -> Arc<ServerState> {
    let loaded = config(&format!("{MODEL_LIST}{extra_yaml}"), &[]);
    let state = started_state(&loaded).await;
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    state
}

pub(super) fn alert_update(
    alerting: Option<Vec<AlertDestination>>,
    alert_types: Option<Vec<AlertType>>,
) -> ProxyLoggingUpdate {
    ProxyLoggingUpdate {
        alerting,
        alerting_threshold: None,
        alert_types,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    }
}

// Slack alerting with every given type sent to the fixture webhook, so no SLACK_WEBHOOK_URL is needed
pub(super) fn configure(logging: &ProxyLogging, alert_types: Vec<AlertType>) {
    let urls = alert_types
        .iter()
        .map(|alert_type| (*alert_type, RawWebhookUrl::Single(WEBHOOK_URL.to_owned())))
        .collect();
    let mut update = alert_update(Some(vec![AlertDestination::Slack]), Some(alert_types));
    update.alert_to_webhook_url = Some(urls);
    update_values(logging, update).unwrap();
}

// The alerts waiting for the fixture webhook, as (alert type, text); the flush runs only after its interval
pub(super) fn queued(logging: &ProxyLogging) -> Vec<(AlertType, String)> {
    let pending = logging.slack_alerting().snapshot().delivery.queue.pending();
    pending
        .into_iter()
        .filter(|item| item.url.expose_secret() == WEBHOOK_URL)
        .map(|item| (item.alert_type, item.payload.text))
        .collect()
}

pub(super) fn handles(logging: &ProxyLogging) -> AlertLoggers {
    logging
        .alert_logger_handles
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .unwrap()
}

pub(super) fn registered(logging: &ProxyLogging) -> AlertLoggers {
    logging
        .alert_loggers
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(super) fn slot(state: &ServerState) -> Option<Arc<ProxyAlerts>> {
    state
        .shared
        .failure_alerts
        .alerts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// The alert tasks the slot's ProxyAlerts spawned, run to the end
pub(super) async fn drain(state: &ServerState) {
    let tasks = slot(state).unwrap().tasks.clone();
    assert!(tasks.close());
    tasks.wait().await;
    assert!(tasks.reopen());
}

const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"acompletion","custom_llm_provider":"openai","stream":false,"response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":14,"prompt_tokens":10,"completion_tokens":4,"startTime":100.0,"endTime":110.0,"completionStartTime":100.5,"response_time":10.0,"model_map_information":{},"model":"gpt-4o","model_id":"deployment-1","api_base":"https://outage.example/v1","metadata":{"user_api_key_hash":"caller-1"},"saved_cache_cost":0.0,"request_tags":[],"model_parameters":{},"hidden_params":{}}"#;

// A ten second acompletion on the fixture deployment with four completion tokens
pub(super) fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).unwrap()
}

pub(super) fn failed_payload(class: &str, code: &str) -> StandardLoggingPayload {
    let mut failed = payload();
    failed.error_str = Some("the upstream call failed".to_owned());
    let information = format!(r#"{{"error_code":"{code}","error_class":"{class}"}}"#);
    failed.error_information =
        Some(serde_json::from_str::<ErrorInformation>(&information).unwrap());
    failed
}

pub(super) fn assert_mentions(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part} is missing from {text}");
    }
}

// The capture once it holds the needle; another task on the test's thread writes it
pub(super) async fn logged_with(logs: &LogBuffer, needle: &str) -> String {
    for _ in 0_u16..1_000_u16 {
        if logs.contents().contains(needle) {
            break;
        }
        yield_now().await;
    }
    logs.contents()
}

pub(super) fn event(
    logged: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(logged),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

// Every event the test's thread logs, down to debug; the guard keeps the capture on
pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
