use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_logging::otel::plumbing::context::parent_span::span_context_from_value;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use http::header::HeaderMap;
use indexmap::IndexMap;
use opentelemetry::trace::SpanContext;

use super::{ClientSocket, SetupModelRewriter, WebSocketArgs};
use crate::pass_through_lifecycle::request_prep::errors::{LoggingFailure, PassThroughError};
use betterlite_server_passthrough::passthrough::metadata_tags::with_trace_context;
use betterlite_server_passthrough::passthrough::request_context::{
    PassThroughContextError, PassThroughKey,
};

const PARENT_OTEL_SPAN_KEY: &str = "parent_otel_span";
const FORWARDED_HEADER: &str = "x-goog-user-project";

pub(super) struct RelayCall<'call> {
    pub(super) args: &'call WebSocketArgs,
    pub(super) client: &'call dyn ClientSocket,
    pub(super) auth: &'call UserAPIKeyAuth,
}

pub(super) struct CallStart {
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) call_id: String,
}

// the labels each direction logs with, and the caller's rewrite held with the bounds the await points need
pub(super) struct RelayView<'view> {
    pub(super) endpoint: &'view str,
    pub(super) vertex_endpoint: Option<&'view str>,
    pub(super) rewriter: Option<&'view SetupModelRewriter>,
}

// the user_api_key_dict slice the kwargs and the trace context read, with its parent span parsed once
pub(super) fn key_record(
    auth: &UserAPIKeyAuth,
) -> Result<(PassThroughKey, Option<SpanContext>), PassThroughError> {
    let encoded = serde_json::to_value(auth).map_err(key_metadata_error)?;
    let principal: PrincipalFacts =
        serde_json::from_value(encoded.clone()).map_err(key_metadata_error)?;
    let parent = encoded.get(PARENT_OTEL_SPAN_KEY).cloned();
    let parent_span = parent.as_ref().and_then(|value| {
        let model = serde_json::from_value::<OtelModelValue>(value.clone()).ok()?;
        span_context_from_value(&model)
    });
    let parent_json = parent.map_or(Ok(Json::Null), |value| {
        serde_json::from_value::<Json>(value).map_err(key_metadata_error)
    })?;
    let key = PassThroughKey {
        principal,
        parent_otel_span: parent_json,
        model_max_budget: None,
        team_model_max_budget: None,
        user_model_max_budget: None,
        end_user_model_max_budget: None,
    };
    Ok((key, parent_span))
}

const fn key_metadata_error(source: serde_json::Error) -> PassThroughError {
    PassThroughError::Logging {
        source: LoggingFailure::Context {
            source: PassThroughContextError::KeyMetadata { source },
        },
    }
}

// custom_headers first, then only the forwarded Goog header, then the trace context: plain keys, no folding
pub(super) fn upstream_headers(
    args: &WebSocketArgs,
    client_headers: &HeaderMap,
    parent_span: Option<&SpanContext>,
) -> IndexMap<String, String> {
    let mut headers = args.custom_headers.clone();
    if args.forward_headers {
        for (name, value) in client_headers {
            if !name.as_str().eq_ignore_ascii_case(FORWARDED_HEADER) {
                continue;
            }
            let text: String = value.as_bytes().iter().copied().map(char::from).collect();
            headers.insert(FORWARDED_HEADER.to_owned(), text);
        }
    }
    with_trace_context(&headers, parent_span, &RequestTraceContext::default())
}
