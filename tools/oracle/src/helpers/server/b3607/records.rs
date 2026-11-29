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
use chrono::SecondsFormat;
use http::Method;
use indexmap::IndexMap;
use serde_json::{Map, Value};

// The early-exit leaves, recorded with the arguments LiteLLM hands them, and the final success dispatch.
#[derive(Default)]
pub(super) struct Recorder {
    stored: Mutex<Stored>,
}

#[derive(Default)]
struct Stored {
    early: Option<Value>,
    dispatch: Option<Value>,
}

impl Recorder {
    pub(super) fn records(&self) -> (Value, Value) {
        let stored = self.stored.lock().unwrap_or_else(PoisonError::into_inner);
        (
            stored.early.clone().unwrap_or(Value::Null),
            stored.dispatch.clone().unwrap_or(Value::Null),
        )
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
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .early = Some(record(View::Tinyfish(&call)));
    }
}

impl AssemblyAiRelayLogging for Recorder {
    fn should_log_request(&self, _method: &Method) -> bool {
        true
    }

    fn log(&self, call: AssemblyAiCall<'_>) {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .early = Some(record(View::Assembly(&call)));
    }
}

impl TranscribeJobScheduler for Recorder {
    fn schedule(&self, call: TranscribeScheduleCall<'_>) {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .early = Some(record(View::Transcribe(&call)));
    }
}

#[async_trait]
impl StreamSuccessDispatch for Recorder {
    async fn dispatch_success(&self, call: StreamSuccessCall<'_>) {
        self.stored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dispatch = Some(record(View::Dispatch(&call)));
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

#[derive(Clone, Copy)]
enum View<'call, 'data> {
    Tinyfish(&'call TinyfishRunStart<'data>),
    Assembly(&'call AssemblyAiCall<'data>),
    Transcribe(&'call TranscribeScheduleCall<'data>),
    Dispatch(&'call StreamSuccessCall<'data>),
}

// Each leaf's record as LiteLLM hands its arguments over, then the shared timing.
fn record(view: View<'_, '_>) -> Value {
    let mut value = match view {
        View::Tinyfish(call) => serde_json::json!({
            "kind": "tinyfish",
            "response_body": json_or_null(call.response_body),
            "result": call.result,
            "kwargs": call.kwargs.entries,
        }),
        View::Assembly(call) => serde_json::json!({
            "kind": "assembly_ai",
            "request_method": call.exchange.request_method.as_str(),
            "response_body": json_or_null(Some(&call.response_body)),
            "url_route": call.url_route,
            "result": call.result,
            "kwargs": call.kwargs.entries,
        }),
        View::Transcribe(call) => {
            let mut entries = call.kwargs.entries.clone();
            entries.insert(STANDARD_PAYLOAD_KEY.to_owned(), call.payload.to_json());
            serde_json::json!({
                "kind": "transcribe",
                "response_body": map_or_null(call.response_body),
                "url_route": call.url_route,
                "result": call.result,
                "request_body": map_or_null(Some(call.request_body)),
                "kwargs": entries,
            })
        }
        View::Dispatch(call) => serde_json::json!({
            "response": json_or_null(Some(call.result.response())),
            "kwargs": call.kwargs.entries,
        }),
    };
    if let Value::Object(object) = &mut value {
        add_timing(object, view);
    }
    value
}

fn add_timing(object: &mut Map<String, Value>, view: View<'_, '_>) {
    let (start_time, end_time, cache_hit) = match view {
        View::Tinyfish(call) => (call.start_time, None, call.cache_hit),
        View::Assembly(call) => (call.start_time, Some(call.end_time), call.cache_hit),
        View::Transcribe(call) => (call.start_time, Some(call.end_time), call.cache_hit),
        View::Dispatch(call) => (call.start_time, Some(call.end_time), call.cache_hit),
    };
    let start_text = start_time.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    object.insert("start_time".to_owned(), Value::String(start_text));
    if let Some(moment) = end_time {
        let end_text = moment.to_rfc3339_opts(SecondsFormat::AutoSi, true);
        object.insert("end_time".to_owned(), Value::String(end_text));
    }
    object.insert("cache_hit".to_owned(), Value::Bool(cache_hit));
}

pub(super) fn details_of(logging_obj: &StreamLoggingObject) -> Value {
    logging_obj
        .read(&mut |logging| {
            let details = &logging.model_call_details;
            serde_json::json!({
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
