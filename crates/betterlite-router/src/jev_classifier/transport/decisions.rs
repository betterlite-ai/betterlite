use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use serde_json::Number;

use super::{JevDispatch, JevTransportError};

// RouterJevClassifierClient.evaluate's adecisions keywords in its order, with no retry and no fallback
pub fn decisions_request(dispatch: &JevDispatch) -> Result<RequestMap, JevTransportError> {
    // serde_json's Value sorts object keys in this workspace, so the questions pass through text
    let questions = serde_json::to_string(&dispatch.questions)
        .and_then(|text| serde_json::from_str::<Json>(&text))
        .map_err(|_error| JevTransportError::Failed {
            message: "the Jev questions cannot be serialized".to_owned(),
        })?;
    let mut request = RequestMap::new();
    request.insert("model".to_owned(), Json::Text(dispatch.model.clone()));
    request.insert("state".to_owned(), Json::Text(dispatch.state.clone()));
    request.insert("questions".to_owned(), questions);
    let seconds = Number::from_f64(dispatch.timeout.as_secs_f64());
    request.insert(
        "timeout".to_owned(),
        seconds.map_or(Json::Null, Json::Number),
    );
    request.insert("num_retries".to_owned(), Json::Number(Number::from(0_u8)));
    request.insert("disable_fallbacks".to_owned(), Json::Bool(true));
    request.insert(
        "metadata".to_owned(),
        Json::Object(dispatch.metadata.clone()),
    );
    request.insert(
        "proxy_server_request".to_owned(),
        dispatch.proxy_server_request.clone(),
    );
    request.insert(
        "turn_off_message_logging".to_owned(),
        dispatch
            .turn_off_message_logging
            .map_or(Json::Null, Json::Bool),
    );
    request.extend(dispatch.session.clone());
    Ok(request)
}
