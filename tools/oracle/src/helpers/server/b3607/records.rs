use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_logging::passthrough_logging_state::usage::UPSTREAM_REPORTED_USAGE_KEY;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server::pass_through_logging::provider_dispatch::dispatcher::NormalizedPassthroughPayload;
use betterlite_server::pass_through_logging::provider_dispatch::error::ProviderLogError;
use betterlite_server::pass_through_logging::provider_dispatch::input::ProviderLogInput;
use betterlite_server::pass_through_logging::success_completion::completion::PassthroughNormalizer;
use betterlite_server::pass_through_logging::success_completion::early_exit::{
    AssemblyAiCall, AssemblyAiRelayLogging, STANDARD_PAYLOAD_KEY, TinyfishRunBilling,
    TinyfishRunStart, TranscribeJobScheduler, TranscribeScheduleCall,
};
use betterlite_server::pass_through_logging::success_completion::state::{
    COMBINED_USAGE_KEY, PAYLOAD_KEY, RESPONSE_COST_KEY,
};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use http::Method;
use indexmap::IndexMap;
use serde_json::{Value, json};

// The early-exit leaves, recorded with the arguments LiteLLM hands them, and the final success dispatch.
#[derive(Default)]
pub(super) struct Recorder {
    early: Mutex<Option<Value>>,
    dispatch: Mutex<Option<Value>>,
}

impl Recorder {
    fn record_early(&self, record: Value) {
        *self.early.lock().unwrap_or_else(PoisonError::into_inner) = Some(record);
    }

    fn record_dispatch(&self, record: Value) {
        *self.dispatch.lock().unwrap_or_else(PoisonError::into_inner) = Some(record);
    }

    pub(super) fn early_exit(&self) -> Value {
        let record = self
            .early
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        record.unwrap_or(Value::Null)
    }

    pub(super) fn dispatched(&self) -> Value {
        let record = self
            .dispatch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        record.unwrap_or(Value::Null)
    }
}

impl TinyfishRunBilling for Recorder {
    fn should_log_request(&self, _method: &Method, _url_route: &str) -> bool {
        true
    }

    fn is_run_async_route(&self, _url_route: &str) -> bool {
        false
    }

    fn start_async_run_billing(&self, call: TinyfishRunStart<'_>) {
        self.record_early(tinyfish_record(&call));
    }
}

impl AssemblyAiRelayLogging for Recorder {
    fn should_log_request(&self, _method: &Method) -> bool {
        true
    }

    fn log(&self, call: AssemblyAiCall<'_>) {
        self.record_early(assembly_record(&call));
    }
}

impl TranscribeJobScheduler for Recorder {
    fn schedule(&self, call: TranscribeScheduleCall<'_>) {
        self.record_early(transcribe_record(&call));
    }
}

#[async_trait]
impl StreamSuccessDispatch for Recorder {
    async fn dispatch_success(&self, call: StreamSuccessCall<'_>) {
        self.record_dispatch(dispatch_record(&call));
    }
}

// B3606's normalize step, pinned to the pass-through answer the handler builds when nothing more specific comes back.
pub(super) struct Normalizer;

#[async_trait]
impl PassthroughNormalizer for Normalizer {
    async fn normalize(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError> {
        Ok(NormalizedPassthroughPayload {
            // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
            standard_logging_response_object: None,
            kwargs: input.kwargs,
        })
    }
}

fn tinyfish_record(call: &TinyfishRunStart<'_>) -> Value {
    json!({
        "kind": "tinyfish",
        "response_body": json_or_null(call.response_body),
        "result": call.result,
        "start_time": time_text(call.start_time),
        "cache_hit": call.cache_hit,
        "kwargs": kwargs_json(&call.kwargs.entries),
    })
}

fn assembly_record(call: &AssemblyAiCall<'_>) -> Value {
    json!({
        "kind": "assembly_ai",
        "request_method": call.exchange.request_method.as_str(),
        "response_body": json_or_null(Some(&call.response_body)),
        "url_route": call.url_route,
        "result": call.result,
        "start_time": time_text(call.start_time),
        "end_time": time_text(call.end_time),
        "cache_hit": call.cache_hit,
        "kwargs": kwargs_json(&call.kwargs.entries),
    })
}

// LiteLLM passes standard_pass_through_logging_payload to the scheduler in the kwargs; B3646's adapter adds it back.
fn transcribe_record(call: &TranscribeScheduleCall<'_>) -> Value {
    let mut entries = call.kwargs.entries.clone();
    entries.insert(STANDARD_PAYLOAD_KEY.to_owned(), call.payload.to_json());
    json!({
        "kind": "transcribe",
        "response_body": map_or_null(call.response_body),
        "url_route": call.url_route,
        "result": call.result,
        "start_time": time_text(call.start_time),
        "end_time": time_text(call.end_time),
        "cache_hit": call.cache_hit,
        "request_body": map_or_null(Some(call.request_body)),
        "kwargs": kwargs_json(&entries),
    })
}

fn dispatch_record(call: &StreamSuccessCall<'_>) -> Value {
    json!({
        "response": json_or_null(Some(call.result.response())),
        "start_time": time_text(call.start_time),
        "end_time": time_text(call.end_time),
        "cache_hit": call.cache_hit,
        "kwargs": kwargs_json(&call.kwargs.entries),
    })
}

pub(super) fn details_of(logging_obj: &StreamLoggingObject) -> Value {
    logging_obj
        .read(&mut |logging| {
            let details = &logging.model_call_details;
            json!({
                "passthrough_logging_payload": detail(details, PAYLOAD_KEY),
                "response_cost": detail(details, RESPONSE_COST_KEY),
                "upstream_reported_usage": detail(details, UPSTREAM_REPORTED_USAGE_KEY),
                "combined_usage_object": detail(details, COMBINED_USAGE_KEY),
            })
        })
        .unwrap_or(Value::Null)
}

fn detail(details: &IndexMap<String, Json>, key: &str) -> Value {
    details
        .get(key)
        .map_or(Value::Null, |value| json_or_null(Some(value)))
}

fn json_or_null(value: Option<&Json>) -> Value {
    value.map_or(Value::Null, |value| {
        serde_json::to_value(value).unwrap_or(Value::Null)
    })
}

fn map_or_null(value: Option<&JsonMap>) -> Value {
    value.map_or(Value::Null, |value| {
        serde_json::to_value(value).unwrap_or(Value::Null)
    })
}

fn kwargs_json(entries: &IndexMap<String, Json>) -> Value {
    serde_json::to_value(entries).unwrap_or(Value::Null)
}

fn time_text(time: DateTime<FixedOffset>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}
