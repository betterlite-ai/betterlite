#![cfg(test)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use url::Url;
use uuid::Uuid;

use super::errors::{BodyFailure, LoggingFailure, PassThroughError, UpstreamFailure};
use super::logging::PASS_THROUGH_FUNCTION_ID;
use super::send::UpstreamSender;
use super::types::{
    FailureCause, IncomingRequest, PassThroughArgs, PreparedRequest, ProxyHooks as _, ResponseView,
};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use support::{Harness, RecordingHooks};

fn empty_response(status: u16) -> ResponseView {
    ResponseView {
        status,
        headers: HeaderMap::new(),
    }
}

fn object(value: &Json) -> IndexMap<String, Json> {
    match value {
        Json::Object(fields) => fields.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("expected a JSON object")
        }
    }
}

fn text(value: &Json) -> String {
    match value {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("expected JSON text")
        }
    }
}

async fn send(
    prepared: &PreparedRequest,
    req: &IncomingRequest,
) -> Result<StreamResponse, PassThroughError> {
    UpstreamSender {
        client: support::client(),
    }
    .send(prepared, req)
    .await
}

async fn buffered(response: StreamResponse) -> UpstreamResponse {
    response.buffered(4096).await.unwrap()
}

fn target_args(url: &Url) -> PassThroughArgs {
    let mut args = support::args();
    args.target = url.as_str().to_owned();
    args
}

fn prepared_for_pre_call() -> PreparedRequest {
    let mut args = support::args();
    args.target = "https://upstream.example/v1/chat?existing=1".to_owned();
    args.query_params = Some(support::pairs("page=2"));
    args.forward_headers = Some(true);
    args.custom_headers = support::headers(&[("x-custom", "custom")]);
    let mut req = support::request(r#"{"model":"m"}"#);
    req.headers = support::headers(&[("x-request", "request")]);
    Harness::new().ok(&args, &req)
}

include!("tests/prepare.rs");
include!("tests/query.rs");
include!("tests/body.rs");
include!("tests/logging.rs");
include!("tests/stream.rs");
include!("tests/send.rs");
include!("tests/errors.rs");
