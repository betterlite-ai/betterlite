use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_models::passthrough_policies::header_forwarding::forward_headers_from_request;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use indexmap::map::Entry;
use opentelemetry::trace::SpanContext;

use super::errors::{PassThroughError, UpstreamFailure};
use super::types::{IncomingRequest, PassThroughArgs};
use crate::passthrough::metadata_tags::with_trace_context;

pub(super) fn upstream_headers(
    args: &PassThroughArgs,
    req: &IncomingRequest,
    parent: Option<&SpanContext>,
) -> Result<HeaderMap, PassThroughError> {
    let request = header_text(&req.headers);
    let custom = header_text(&args.custom_headers);
    let forwarded =
        forward_headers_from_request(&request, custom, args.forward_headers.unwrap_or(false));
    let traced = with_trace_context(&forwarded, parent, &RequestTraceContext::default());
    to_header_map(traced)
}

fn header_text(map: &HeaderMap) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    for (name, value) in map {
        // Starlette decodes header bytes as latin-1, so a value that is not UTF-8 keeps every byte as a character
        let text: String = value.as_bytes().iter().copied().map(char::from).collect();
        match headers.entry(name.as_str().to_owned()) {
            Entry::Vacant(entry) => {
                entry.insert(text);
            }
            Entry::Occupied(mut entry) => {
                entry.get_mut().push_str(", ");
                entry.get_mut().push_str(&text);
            }
        }
    }
    headers
}

fn to_header_map(headers: IndexMap<String, String>) -> Result<HeaderMap, PassThroughError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            PassThroughError::Upstream {
                source: UpstreamFailure::HeaderName {
                    header: name.clone(),
                    source,
                },
            }
        })?;
        // every value above is a latin-1 character per header byte, so each character is one byte
        let bytes: Vec<u8> = value
            .chars()
            .map(|character| u8::try_from(u32::from(character)).unwrap_or(b'?'))
            .collect();
        let header_value =
            HeaderValue::from_bytes(&bytes).map_err(|source| PassThroughError::Upstream {
                source: UpstreamFailure::HeaderValue {
                    header: name,
                    source,
                },
            })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}
