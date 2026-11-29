#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::{
    PassThroughResponse, UpstreamBodyText,
};
use betterlite_logging::passthrough_logging_state::usage::{
    PassThroughCallState, UPSTREAM_REPORTED_USAGE_KEY, UpstreamReportedUsage,
};
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use url::Url;

use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use crate::pass_through_logging::success_completion::completion::SuccessCompletionError;
use crate::pass_through_logging::success_completion::early_exit::{
    AssemblyAiCall, STANDARD_PAYLOAD_KEY, TinyfishRunStart, TranscribeScheduleCall,
    assembly_log_call, async_run, transcribe_schedule,
};
use crate::pass_through_logging::success_completion::exchange::{
    ExchangeBody, decode_response_text,
};
use crate::pass_through_logging::success_completion::path::{
    CompletionPath, CompletionRoute, select_completion_path,
};
use crate::pass_through_logging::success_completion::state::{
    COMBINED_USAGE_KEY, PAYLOAD_KEY, PassThroughRequestState, RESPONSE_COST_KEY,
    record_on_logging_object,
};
use crate::pass_through_logging::transcribe_logging::ScheduleInput;

use super::test_support::*;

include!("tests/path.rs");
include!("tests/early_exit.rs");
include!("tests/normalize_cost.rs");
include!("tests/dispatch_state.rs");
include!("tests/text.rs");
include!("tests/adapters.rs");

#[rstest]
fn replays_the_passthrough_response_text_corpus(
    #[files("fuzz/corpus/passthrough_response_text/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let split = bytes.iter().position(|byte| *byte == b'\n');
    let (content_type, body) = match split {
        Some(index) => (&bytes[..index], &bytes[index + 1..]),
        None => (&bytes[..], &[][..]),
    };
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_bytes(content_type) {
        headers.insert(http::header::CONTENT_TYPE, value);
    }
    drop(decode_response_text(
        &headers,
        &ExchangeBody::Bytes(Bytes::copy_from_slice(body)),
    ));
}
