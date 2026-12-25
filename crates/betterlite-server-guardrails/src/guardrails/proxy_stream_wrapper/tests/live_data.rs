use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_logging::fields::response::ServedTexts;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_models::decisions::Json;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::support::{FakeCallback, FakeRunner, FakeTranslation, Harness};
use super::{source, text};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::proxy_stream_wrapper::chain::ProxyStreamWrapper;
use crate::guardrails::proxy_stream_wrapper::env::SharedRequestData;
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;

// the parked log as the deferred run reads it: what the live handle holds at the moment the wrapper fires
struct FiredWith {
    live: SharedRequestData,
    seen: Mutex<Option<RequestData>>,
}

impl ParkedStreamLogging for FiredWith {
    fn record_served_texts(&self, _texts: Option<ServedTexts>) {}

    fn parked_assembled(&self) -> Option<Json> {
        None
    }

    fn take_deferred(&self) -> Option<StreamLoggingJob> {
        let current = self
            .live
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(current);
        None
    }

    fn clear_deferred(&self) {}

    fn schedule_deferred(&self, _job: StreamLoggingJob) {}

    fn record_assembled_for_failure(&self, _assembled: &Json) {}
}

// the handle as the arming filled it, before the wrapper moves the request data in
fn fired_with() -> FiredWith {
    let armed = RequestData::from([(String::from("arming"), GuardrailValue::Boolean(true))]);
    FiredWith {
        live: SharedRequestData(Arc::new(Mutex::new(armed))),
        seen: Mutex::new(None),
    }
}

fn wrapper_over<'test>(
    harness: &'test Harness,
    logging: &'test FiredWith,
    live_data: Option<&'test SharedRequestData>,
) -> ProxyStreamWrapper<'test, FakeTranslation, FakeRunner> {
    ProxyStreamWrapper {
        callbacks: &harness.callbacks,
        pipelines: &harness.pipelines,
        runner: &harness.runner,
        registry: &harness.registry,
        routes: &harness.routes,
        principal: &harness.principal,
        tool_calls: &harness.tool_calls,
        request_route: Some("/chat"),
        logging: Some(logging),
        live_data,
    }
}

fn writing_harness() -> Harness {
    let callback = Arc::new(
        FakeCallback::guardrail("writer").writing("hook_key", GuardrailValue::Boolean(true)),
    );
    Harness::new().callbacks(vec![(callback, IteratorKind::Override)])
}

// one served item through the wrapper, and the request data the wrapper flushed back to the caller
async fn wrapped(
    wrapper: &ProxyStreamWrapper<'_, FakeTranslation, FakeRunner>,
    harness: &Harness,
) -> RequestData {
    let mut data = RequestData::from([(
        String::from("model"),
        GuardrailValue::Text(String::from("gpt-4o")),
    )]);
    let items: Vec<Result<StreamItem, StreamWrapError>> = wrapper
        .wrap(
            stream::iter(source(vec![text("x")])),
            &harness.api_key,
            &mut data,
        )
        .collect()
        .await;
    assert_eq!(items.len(), 1);
    data
}

#[tokio::test]
async fn live_data_stage_write_is_in_the_handle_when_the_log_fires() {
    let harness = writing_harness();
    let logging = fired_with();
    let armed = wrapper_over(&harness, &logging, Some(&logging.live));
    let flushed = wrapped(&armed, &harness).await;
    let seen = logging
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the wrapper fired the parked log");
    assert_eq!(seen.get("hook_key"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        seen.get("model"),
        Some(&GuardrailValue::Text(String::from("gpt-4o")))
    );
    // the wrapper moved its own request data into the handle, so the arming's copy is replaced
    assert_eq!(seen.get("arming"), None);
    assert_eq!(
        flushed.get("hook_key"),
        Some(&GuardrailValue::Boolean(true))
    );
}

#[tokio::test]
async fn live_data_absent_keeps_the_wrappers_own_map() {
    let harness = writing_harness();
    let logging = fired_with();
    let unarmed = wrapper_over(&harness, &logging, None);
    let flushed = wrapped(&unarmed, &harness).await;
    assert_eq!(
        flushed.get("hook_key"),
        Some(&GuardrailValue::Boolean(true))
    );
    let live = logging.live.0.lock().unwrap().clone();
    assert_eq!(
        live,
        RequestData::from([(String::from("arming"), GuardrailValue::Boolean(true))])
    );
}
