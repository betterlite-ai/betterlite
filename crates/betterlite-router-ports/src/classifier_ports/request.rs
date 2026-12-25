use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use serde_json::Number;

use super::CallView;
use super::error::ClassifierPortError;

// the keywords _call_classifier_model passes, in its order: the call controls, the payload, the output limit, the parent session
pub(super) fn classifier_request(view: &CallView<'_>) -> Result<RequestMap, ClassifierPortError> {
    let mut request = RequestMap::new();
    request.insert("model".to_owned(), Json::Text(view.model.to_owned()));
    request.insert("stream".to_owned(), Json::Bool(false));
    let seconds = Number::from_f64(view.timeout.as_secs_f64());
    request.insert(
        "timeout".to_owned(),
        seconds.map_or(Json::Null, Json::Number),
    );
    request.insert("num_retries".to_owned(), Json::Number(Number::from(0_u8)));
    request.insert("disable_fallbacks".to_owned(), Json::Bool(true));
    request.insert("metadata".to_owned(), Json::Object(view.metadata.clone()));
    request.insert(
        "proxy_server_request".to_owned(),
        view.proxy_server_request.clone(),
    );
    // LiteLLM passes the keyword even when the request sets no flag
    request.insert(
        "turn_off_message_logging".to_owned(),
        view.turn_off_message_logging.map_or(Json::Null, Json::Bool),
    );
    let limit_key = payload(view, &mut request)?;
    if let Some(limit) = view.output_limit {
        request.insert(limit_key.to_owned(), Json::Number(Number::from(limit)));
    }
    request.extend(view.session.clone());
    Ok(request)
}

// the Responses fields of a delegated task, or the chat body; the answer names the output limit's key on that leg
fn payload(
    view: &CallView<'_>,
    request: &mut RequestMap,
) -> Result<&'static str, ClassifierPortError> {
    // serde_json's Value sorts object keys in this workspace, so the typed parts pass through text to keep their field order
    let Some(native) = view.native else {
        request.insert(
            "messages".to_owned(),
            serde_json::from_str(&serde_json::to_string(view.messages)?)?,
        );
        request.insert("response_format".to_owned(), view.response_format.clone());
        if let Some(effort) = view.reasoning_effort {
            request.insert("reasoning_effort".to_owned(), Json::Text(effort.to_owned()));
        }
        return Ok("max_tokens");
    };
    let fields: RequestMap = serde_json::from_str(&serde_json::to_string(native)?)?;
    request.extend(fields);
    Ok("max_output_tokens")
}
