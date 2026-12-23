#![cfg(test)]

mod collaborators;
mod support;
mod upstream;

use std::collections::BTreeMap;

use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::passthrough_logging_state::usage::UPSTREAM_REPORTED_USAGE_KEY;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamJobKind;
use betterlite_logging::passthrough_stream_logging::types::EndpointType as StreamEndpointType;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use http::header::{HeaderMap, HeaderValue};
use rstest::rstest;
use url::Url;

use self::support::*;
use self::upstream::*;
use super::super::request_prep::types::{FailureCause, FailureContext};
use super::failure::failure_reply;
use super::logging::{logging_view, principal_facts};
use super::ports::{CustomHeaders as _, MergedCustomHeaders};
use super::reply::index_map_of;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    HttpException, ModifiedResponseError, ProxyHookError,
};
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PAYLOAD_KEY;

include!("tests/stream.rs");
include!("tests/sse.rs");
include!("tests/relay.rs");
include!("tests/usage.rs");
include!("tests/buffered.rs");
include!("tests/guard.rs");
include!("tests/log.rs");
include!("tests/header.rs");
include!("tests/fail.rs");

fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    let Json::Object(fields) = value else {
        panic!("the value should be an object");
    };
    fields
        .get(name)
        .unwrap_or_else(|| panic!("the object should carry {name}"))
}

fn body_text(body: Vec<u8>) -> String {
    String::from_utf8(body).expect("the body should be UTF-8")
}
