#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::HeaderMap;

use crate::pass_through_logging::success_completion::early_exit::{
    TranscribeJobScheduler, TranscribeScheduleCall,
};

pub(crate) struct TranscribeRecord {
    pub(crate) request_method: String,
    pub(crate) request_headers: HeaderMap,
    pub(crate) response_body: Option<JsonMap>,
    pub(crate) logging_obj: Arc<StreamLoggingObject>,
    pub(crate) url_route: String,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) request_body: JsonMap,
    pub(crate) log: Arc<dyn StreamSuccessDispatch>,
    pub(crate) kwargs: PassThroughLoggingKwargs,
    pub(crate) payload: Json,
}

#[derive(Default)]
pub(crate) struct FakeTranscribe {
    calls: Mutex<Vec<TranscribeRecord>>,
}

impl FakeTranscribe {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn records(&self) -> Vec<TranscribeRecord> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

impl From<TranscribeScheduleCall<'_>> for TranscribeRecord {
    fn from(call: TranscribeScheduleCall<'_>) -> Self {
        Self {
            request_method: call.exchange.request_method.as_str().to_owned(),
            request_headers: call.exchange.request_headers.clone(),
            response_body: call.response_body.cloned(),
            logging_obj: call.logging_obj,
            url_route: call.url_route.to_owned(),
            result: call.result.to_owned(),
            start_time: call.start_time,
            end_time: call.end_time,
            cache_hit: call.cache_hit,
            request_body: call.request_body.clone(),
            log: call.log,
            kwargs: call.kwargs.clone(),
            payload: call.payload.to_json(),
        }
    }
}

impl TranscribeJobScheduler for FakeTranscribe {
    fn schedule(&self, call: TranscribeScheduleCall<'_>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(TranscribeRecord::from(call));
    }
}
