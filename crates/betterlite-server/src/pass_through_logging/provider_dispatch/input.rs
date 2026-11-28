use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use url::Url;

// Everything one finished pass-through response carries into the provider dispatch.
pub struct ProviderLogInput<'input> {
    pub logging_obj: &'input StreamLoggingObject,
    pub response: UpstreamResponseView<'input>,
    pub request_method: &'input str,
    pub request_url: &'input Url,
    pub request_headers: &'input HeaderMap,
    pub call_log: &'input mut LoggingState,
    pub response_body: Option<PassThroughResponseBody>,
    pub request_body: &'input JsonMap,
    pub url_route: &'input str,
    pub result: &'input str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub custom_llm_provider: Option<&'input str>,
    pub kwargs: PassThroughLoggingKwargs,
}

// The upstream reply as the proxy saw it: the status, the response headers and the body text LiteLLM decodes.
pub struct UpstreamResponseView<'input> {
    pub status_code: StatusCode,
    pub response_headers: &'input HeaderMap,
    pub body: UpstreamBodyText,
}

// LiteLLM's `dict | list[dict] | None` response body.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PassThroughResponseBody {
    Object(JsonMap),
    List(Vec<JsonMap>),
}
