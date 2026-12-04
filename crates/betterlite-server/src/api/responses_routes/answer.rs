use super::{handler::CreateState, stream};
use crate::api::anthropic_messages_routes::restamp;
use crate::api::responses_read_routes::{
    error::{denial_response, failure_response, internal},
    processor::ProviderFailure,
};
use crate::auth::auth_identity::AuthContext;
use crate::first_byte_sse::ProducedResponse;
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object;
use serde_json::value::RawValue;

pub(super) struct AnswerRequest<'a> {
    pub(super) context: Option<&'a AuthContext>,
    pub(super) background: bool,
    pub(super) request_data: &'a Object,
    pub(super) client_model: Option<&'a str>,
}

pub(super) async fn answer(
    state: &CreateState,
    created: ResponsesResult,
    request: &AnswerRequest<'_>,
    hidden: &Object,
) -> ProducedResponse {
    let plain = match created {
        ResponsesResult::Responses(mut stamped) => {
            let response = &mut stamped.response;
            if request.background
                && matches!(response.status.as_deref(), Some("queued" | "in_progress"))
            {
                let missing = format!("No module named '{}{}'", "litellm_", "enterprise");
                return ProducedResponse::Plain(failure_response(
                    &ProviderFailure::status(500, missing),
                    None,
                ));
            }
            override_response_model(response, hidden, request.request_data, request.client_model);
            if let Some(caller) = request.context
                && let Err(error) = state.read.policy.encrypt(response, &caller.principal)
            {
                return ProducedResponse::Plain(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ));
            }
            Json(response).into_response()
        }
        ResponsesResult::Chat(_) => internal("unexpected unadapted chat response"),
        ResponsesResult::Raw(raw) => {
            raw_answer(raw, hidden, request.request_data, request.client_model)
        }
        ResponsesResult::Live(live) => {
            return stream::answer(
                *live,
                state,
                request.context.cloned(),
                request.request_data,
                request.client_model,
            )
            .await;
        }
        ResponsesResult::Synthetic(value) => match stream::synthetic(*value) {
            Ok(live) => {
                return stream::answer(
                    live,
                    state,
                    request.context.cloned(),
                    request.request_data,
                    request.client_model,
                )
                .await;
            }
            Err(error) => internal(&error.to_string()),
        },
    };
    ProducedResponse::Plain(plain)
}

// _override_openai_response_model for the typed body: the skip rules run, then the attribute is replaced
fn override_response_model(
    response: &mut ResponsesApiResponse,
    hidden: &Object,
    request_data: &Object,
    client_model: Option<&str>,
) {
    let provider_model = response.model.take();
    let mut body = Object::new();
    body.insert(
        "model".to_owned(),
        provider_model
            .clone()
            .map_or(JsonValue::Null, JsonValue::String),
    );
    restamp::override_model(&mut body, hidden, request_data, client_model);
    response.model = match body.remove("model") {
        Some(JsonValue::String(model)) => Some(model),
        Some(_) | None => provider_model,
    };
}

// _override_openai_response_model for a dict body: it rewrites a present model key and nothing else
fn raw_answer(
    raw: Box<RawValue>,
    hidden: &Object,
    request_data: &Object,
    client_model: Option<&str>,
) -> Response {
    let Ok(mut body) = serde_json::from_str::<Object>(raw.get()) else {
        return Json(raw).into_response();
    };
    let before = body.get("model").cloned();
    restamp::override_model(&mut body, hidden, request_data, client_model);
    if body.get("model") == before.as_ref() {
        return Json(raw).into_response();
    }
    Json(body).into_response()
}
