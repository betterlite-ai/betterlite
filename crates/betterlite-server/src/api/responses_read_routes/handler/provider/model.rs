use axum::http::request::Parts;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::restamp;
use crate::auth::auth_context_sources::rewrite::Markers;

pub(super) fn client_model(parts: &Parts, parsed: &JsonMap) -> Option<String> {
    parts
        .extensions
        .get::<Markers>()
        .and_then(|markers| markers.client_model.clone())
        .or_else(|| {
            parsed
                .get("model")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
}

pub(super) fn override_response_model(
    answer: &mut ResponsesApiResponse,
    request_data: &JsonMap,
    client_model: Option<&str>,
) {
    let Some(provider_model) = answer.model.as_ref() else {
        return;
    };
    let model_value = JsonValue::String(provider_model.clone());
    let mut body = JsonMap::from_iter([("model".to_owned(), model_value)]);
    let hidden = JsonMap::new();
    restamp::override_model(&mut body, &hidden, request_data, client_model);
    if let Some(JsonValue::String(model)) = body.get("model") {
        answer.model = Some(model.clone());
    }
}
