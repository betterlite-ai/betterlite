use std::collections::BTreeMap;
use std::str::from_utf8;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use http::header::HeaderMap;

use super::error::FineTuningDispatchError;

pub(super) fn provider_error(response: &UpstreamResponse) -> FineTuningDispatchError {
    let headers = response_headers(&response.headers);
    let body = serde_json::from_slice::<Json>(&response.body).unwrap_or_else(|_source| {
        Json::Text(
            from_utf8(&response.body)
                .map(str::to_owned)
                .unwrap_or_default(),
        )
    });
    FineTuningDispatchError::Provider {
        status: response.status,
        body,
        headers,
    }
}

pub(super) fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

// a key-scan of the provider's error object, the shape the openai client reads
#[must_use]
pub fn error_message(body: &Json) -> String {
    let Json::Object(fields) = body else {
        return String::new();
    };
    let Some(Json::Object(error)) = fields.get("error") else {
        return String::new();
    };
    match error.get("message") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}
