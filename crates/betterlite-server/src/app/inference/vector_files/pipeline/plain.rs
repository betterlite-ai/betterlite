use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::set_response_timing_metrics;
use betterlite_models::call_helpers::response_metadata::{OVERHEAD_MS, RESPONSE_MS, TimingMetrics};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::Raised;
use crate::app::inference::vector_files::calls::FileRoute;
use crate::pre_call::route_type::RouteType;

const ADDITIONAL_HEADERS: &str = "additional_headers";

// the six route types the file routes pass; anything else never reaches the pre-call
pub(super) fn file_call(route_type: RouteType) -> Result<&'static str, LlmApiFailure> {
    let name = <&'static str>::from(route_type);
    match name.parse::<FileRoute>() {
        Ok(_route) => Ok(name),
        Err(_error) => Err(LlmApiFailure::from(Raised {
            status: None,
            message: format!("{name} is not a vector store file call"),
        })),
    }
}

// update_response_metadata on the SDK's plain dict keeps only the timing, on the logging object; the router's own headers (counts, model group, rate limits) stay in the hidden params
pub(super) fn plain_timing(state: &mut LoggingState, hidden: &mut JsonMap) {
    let timing: TimingMetrics = [RESPONSE_MS, OVERHEAD_MS]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), hidden.get(name)?.as_f64()?)))
        .collect();
    let routed: JsonMap = match hidden.remove(ADDITIONAL_HEADERS) {
        Some(JsonValue::Object(headers)) => headers
            .into_iter()
            .filter(|(name, _value)| !name.starts_with("llm_provider-"))
            .collect(),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => JsonMap::new(),
    };
    hidden.clear();
    if !routed.is_empty() {
        hidden.insert(ADDITIONAL_HEADERS.to_owned(), JsonValue::Object(routed));
    }
    set_response_timing_metrics(state, timing);
}
