use std::collections::BTreeMap;
use std::ops::Sub as _;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::outage_alerts::ports::OutageStore as _;
use betterlite_logging::outage_alerts::record::OutageRecord;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_router::latency_sample_math::normalized;
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;
use tokio::time::{sleep, timeout};

use super::served::{
    ANSWER, CHAT_PATH, DEPLOYMENT_ID, FLUSH_ROUNDS, HELLO, Served, chat_config, send, served,
};
use super::support::{
    Captured, FIXTURE_WAIT, Webhook, flush, polled, reload_threshold, route_alerts,
};
use crate::alerting::deployment_reports::deployment_metrics::{
    DailyReportCache as _, metric_keys, metric_number,
};
use crate::app::callbacks::alerting::events::metrics::{DailyMetricsCache, LoggedEvent};
use crate::app::callbacks::alerting::outage::OutageCache;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::failure_logging::tests::request_state;
use crate::guardrails::callback_caps::errors::ProxyHookError;

const RECORDER_NAME: &str = "ParityRecorder";
const OUTAGE: &str =
    r#"{"error":{"message":"the provider is down","type":"server_error","code":"500"}}"#;
// the litellm_params the router stamps on a call it sent to the fixture deployment
const STAMPED: &str = r#"{"acompletion": true, "metadata": {"model_group": "parity-chat", "deployment": "openai/gpt-4o-mini", "model_info": {"id": "parity-deployment"}}}"#;

// registered after startup, so the one-at-a-time dispatch reaches it once the alert loggers before it returned
#[derive(Default)]
struct Recorder {
    successes: Mutex<Vec<Arc<LoggerEvent>>>,
    failures: Mutex<Vec<Arc<LoggerEvent>>>,
}

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &str {
        RECORDER_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    }
}

// the recorder joins the success and failure lists after every logger startup registered
fn recorder(served: &Served) -> Arc<Recorder> {
    let recorder = Arc::new(Recorder::default());
    let logger: Arc<dyn CallbackLogger> = Arc::<Recorder>::clone(&recorder);
    let mut registry = served.state.shared.callbacks.write().unwrap();
    for list in [CallbackList::Success, CallbackList::Failure] {
        let identity = CallbackIdentity {
            class_name: RECORDER_NAME.to_owned(),
            attributes: IndexMap::new(),
        };
        let sink = CallbackSink::Logger(Arc::clone(&logger));
        assert_eq!(
            registry.register(identity, sink, list),
            Registration::Registered
        );
    }
    recorder
}

// the nth event of one kind, once the dispatch delivered it
async fn recorded(events: &Mutex<Vec<Arc<LoggerEvent>>>, index: usize) -> Arc<LoggerEvent> {
    polled(move || async move {
        let seen = events.lock().unwrap_or_else(PoisonError::into_inner);
        seen.get(index).map(Arc::clone)
    })
    .await
    .unwrap()
}

fn daily_cache(served: &Served, event: LoggedEvent) -> DailyMetricsCache {
    DailyMetricsCache {
        cache: served.state.shared.proxy_logging.internal_usage_cache(),
        event,
    }
}

async fn stored_latency(served: &Served) -> Option<f64> {
    let keys = metric_keys(&[DEPLOYMENT_ID.to_owned()]);
    let stored = daily_cache(served, LoggedEvent::Success)
        .get(&keys.latency[0])
        .await;
    stored.as_ref().and_then(metric_number)
}

// SlackAlerting.async_log_success_event's value: the call's seconds over its completion tokens
fn latency_per_token(event: &LoggerEvent) -> f64 {
    let payload = &event.payload;
    let elapsed = payload
        .end_time
        .to_f64()
        .unwrap()
        .sub(payload.start_time.to_f64().unwrap());
    normalized(elapsed, payload.completion_tokens).unwrap()
}

async fn outage_record(served: &Served) -> Option<OutageRecord> {
    let store = OutageCache {
        cache: served.state.shared.proxy_logging.internal_usage_cache(),
    };
    store.get_outage_record(DEPLOYMENT_ID).await.unwrap()
}

// each provider 500 answers before its failure loggers run, so the next call waits until the record counts this one
async fn provider_failures(served: &Served, total: usize) {
    let mut counted = outage_record(served)
        .await
        .map_or(0_usize, |record| record.alerts.len());
    while counted < total {
        let answer = send(served, Method::POST, CHAT_PATH, HELLO).await;
        assert_eq!(
            answer.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{}",
            answer.text
        );
        let expected = counted.saturating_add(1_usize);
        counted = polled(move || async move {
            let count = outage_record(served)
                .await
                .map_or(0_usize, |record| record.alerts.len());
            (count >= expected).then_some(count)
        })
        .await
        .unwrap();
    }
}

// _handle_logging_proxy_only_error: the request's own logging object logs a ProxyException 500 on the fixture deployment through the server's failure runtime, and the recorder's copy of it comes back under one deadline
async fn proxy_only_failure(served: &Served, recorder: &Recorder) -> Arc<LoggerEvent> {
    let exit = FailureExit::for_server(&served.state).unwrap();
    let state = request_state(&exit, STAMPED);
    let error = ProxyHookError::Proxy(Box::new(ProxyException {
        message: "the proxy failed before the provider answered".to_owned(),
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: "500".to_owned(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    }));
    timeout(FIXTURE_WAIT, async {
        exit.logging(&state).async_failure_handler(&error, "").await;
        recorded(&recorder.failures, 4_usize).await
    })
    .await
    .unwrap()
}

// the one post the fifth provider 500 sent, and the record it marked
async fn assert_minor_outage(served: &Served, posts: &[Captured]) {
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/outage");
    let text = &posts[0].text;
    assert!(text.contains("Minor Service Outage"), "{text}");
    assert!(text.contains("\nAPI Errors: 5\n"), "{text}");
    let sent = outage_record(served).await.unwrap();
    assert_eq!(sent.alerts, [500_i64; 5_usize]);
    assert!(sent.minor_alert_sent);
}

#[tokio::test]
async fn a_served_success_adds_its_latency_per_token_and_sends_nothing() {
    let provider = Webhook::answering(StatusCode::OK, ANSWER).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let daily = [AlertType::DailyReports];
    let url = format!("{}/daily", alerts.base);
    route_alerts(
        &served.state.shared.proxy_logging,
        daily.to_vec(),
        &daily,
        &url,
    );
    let recorder = recorder(&served);
    let answer = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    let success = recorded(&recorder.successes, 0_usize).await;
    assert_eq!(success.payload.completion_tokens, 4_i64);
    let latency = stored_latency(&served).await.unwrap();
    assert_eq!(latency.to_bits(), latency_per_token(&success).to_bits());
    let keys = metric_keys(&[DEPLOYMENT_ID.to_owned()]);
    let failed = daily_cache(&served, LoggedEvent::Failure);
    assert_eq!(failed.get(&keys.failed[0]).await, None);
    assert_eq!(provider.finish(1_usize).await.len(), 1_usize);
    assert!(alerts.finish(0_usize).await.is_empty());
    served.shutdown().await;
}

// four provider 500s and a proxy-only 500 stay under the threshold; the fifth provider 500 sends one minor outage over five errors
#[tokio::test]
async fn the_fifth_provider_500_sends_one_minor_outage_and_a_proxy_500_never_counts() {
    let provider = Webhook::answering(StatusCode::INTERNAL_SERVER_ERROR, OUTAGE).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let logging = &served.state.shared.proxy_logging;
    let outage = [AlertType::OutageAlerts];
    let url = format!("{}/outage", alerts.base);
    route_alerts(logging, outage.to_vec(), &outage, &url);
    let recorder = recorder(&served);
    provider_failures(&served, 4_usize).await;
    let counted = outage_record(&served).await.unwrap();
    assert_eq!(counted.alerts, [500_i64; 4_usize]);
    assert!(!counted.minor_alert_sent);
    // the fourth provider failure reached the recorder, so the next one it holds is the proxy-only failure
    let _fourth = recorded(&recorder.failures, 3_usize).await;
    let proxy_only = proxy_only_failure(&served, &recorder).await;
    // it names the fixture deployment, so only its ProxyException class keeps it out of the record
    assert_eq!(proxy_only.payload.model_id.as_deref(), Some(DEPLOYMENT_ID));
    assert_eq!(outage_record(&served).await.unwrap(), counted);
    flush(logging).await;
    assert_eq!(alerts.count(), 0_usize);
    provider_failures(&served, 5_usize).await;
    // the periodic flush sends the queued alert, and two more rounds would carry any second one
    assert!(alerts.arrived(1_usize).await);
    sleep(FLUSH_ROUNDS).await;
    assert_minor_outage(&served, &alerts.finish(1_usize).await).await;
    let _provider = provider.finish(5_usize).await;
    served.shutdown().await;
}

// the latency logger reads the runtime's threshold per call, so only the call after a reload below its latency alerts
#[tokio::test]
async fn a_slow_response_alerts_with_the_reloaded_threshold() {
    let provider = Webhook::answering(StatusCode::OK, ANSWER).await;
    let alerts = Webhook::start().await;
    let served = served(&chat_config(&provider), &[]).await;
    let logging = &served.state.shared.proxy_logging;
    let watched = [AlertType::DailyReports, AlertType::LlmTooSlow];
    let url = format!("{}/slow", alerts.base);
    route_alerts(logging, watched.to_vec(), &watched, &url);
    let recorder = recorder(&served);
    let first = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text);
    let _first_dispatch = recorded(&recorder.successes, 0_usize).await;
    // the first call finished under the configured 600 second threshold, so nothing waits to be sent
    flush(logging).await;
    assert_eq!(alerts.count(), 0_usize);
    reload_threshold(logging, 0.0_f64);
    let second = send(&served, Method::POST, CHAT_PATH, HELLO).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text);
    let _second_dispatch = recorded(&recorder.successes, 1_usize).await;
    flush(logging).await;
    let posts = alerts.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    let text = &posts[0].text;
    assert!(text.starts_with("Alert type: `llm_too_slow`"), "{text}");
    assert!(text.contains("> Alerting threshold: 0.0s`"), "{text}");
    let _provider = provider.finish(2_usize).await;
    served.shutdown().await;
}
