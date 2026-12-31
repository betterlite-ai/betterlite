use axum::http::{HeaderMap, HeaderValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::response_tail::{header_cost, header_input, header_view};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersError, KeyHeaderView};
use crate::routes::chat::Stepped;
use crate::routes::chat::headers::is_regional_model;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MODEL_GROUP: &str = "x-litellm-model-group";
const MODEL_NAME: &str = "x-litellm-model-name";
const API_BASE: &str = "x-litellm-model-api-base";
const METADATA_BUCKETS: [&str; 2] = ["litellm_metadata", "metadata"];

#[derive(Debug, thiserror::Error)]
pub(crate) enum RoutedHeadersError {
    #[error(transparent)]
    Key(#[from] CustomHeadersError),
    #[error(transparent)]
    Logging(#[from] ResponseRewriteError),
}

// get_custom_headers over the router's answer: its hidden params, the logging object its last attempt wrote, and the group that attempt routed to
pub(crate) fn routed_headers(
    step: &Stepped,
    logging: &LoggingState,
    hidden: &JsonMap,
    call_id: &str,
) -> Result<(HeaderMap, Option<String>), RoutedHeadersError> {
    let view = KeyHeaderView::from_key(&step.hooked.hooks.key)?;
    let data = &step.hooked.data;
    let cost = header_cost(hidden, data);
    let mut input = header_input(view, Some(call_id), hidden, data, cost);
    input.version = Some(VERSION.to_owned());
    input.logging = Some(header_view(logging)?);
    let group = model_group(logging);
    if let Some(name) = &group {
        input
            .extra
            .push((MODEL_GROUP.to_owned(), JsonValue::from(name.as_str())));
    }
    let timing = step.server.config.sections.detailed_timing;
    let mut headers = custom_headers(&input, timing);
    let model = hidden.get("litellm_model_name").and_then(JsonValue::as_str);
    // the deployment the answering attempt called, as the SDK stamped it on the response
    if let Some(name) = model.and_then(|text| HeaderValue::try_from(text).ok()) {
        headers.insert(MODEL_NAME, name);
    }
    // a regional deployment resolves its base from the environment at call time, so B10230's empty header stays (docs/deviations/B10230.yaml)
    if !headers.contains_key(API_BASE) && model.is_some_and(is_regional_model) {
        headers.insert(API_BASE, HeaderValue::from_static(""));
    }
    Ok((headers, group))
}

// make_call's model_group is the group of the attempt that answered, which _update_kwargs_with_deployment wrote into the call's metadata
fn model_group(logging: &LoggingState) -> Option<String> {
    METADATA_BUCKETS.into_iter().find_map(|bucket| {
        let Some(Json::Object(fields)) = logging.litellm_params.get(bucket) else {
            return None;
        };
        match fields.get("model_group") {
            Some(Json::Text(group)) => Some(group.clone()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        }
    })
}
