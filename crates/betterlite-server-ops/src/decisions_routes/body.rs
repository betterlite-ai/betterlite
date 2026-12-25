use axum::body::{Body, to_bytes};
use betterlite_core::api::request_destination::RequestData;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::openai::DecisionRequestBody;
use betterlite_models::decisions::systemone::DecisionsRequestBody;

use super::error::DecisionsRouteError;
use super::state::DecisionRoute;

// the same 16 MiB the outbound client buffers, applied to the body we take in
const REQUEST_BODY_LIMIT: usize = TransportLimits::DEFAULT.body_bytes;

pub(crate) async fn read(body: Body) -> Result<RequestData, DecisionsRouteError> {
    let bytes = to_bytes(body, REQUEST_BODY_LIMIT).await.map_err(|error| {
        DecisionsRouteError::InvalidRequest {
            detail: error.to_string(),
            model: String::new(),
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|error| DecisionsRouteError::InvalidRequest {
        detail: error.to_string(),
        model: String::new(),
    })
}

pub(crate) fn validate(
    route: DecisionRoute,
    data: &RequestData,
) -> Result<(), DecisionsRouteError> {
    let mut checked = data.clone();
    checked.shift_remove("safety_identifier");
    let encoded =
        serde_json::to_vec(&checked).map_err(|error| DecisionsRouteError::InvalidRequest {
            detail: error.to_string(),
            model: model_text(data),
        })?;
    let parsed = match route {
        DecisionRoute::SystemOne => {
            serde_json::from_slice::<DecisionsRequestBody>(&encoded).map(|_| ())
        }
        DecisionRoute::Decisions => {
            serde_json::from_slice::<DecisionRequestBody>(&encoded).map(|_| ())
        }
    };
    parsed.map_err(|error| DecisionsRouteError::InvalidRequest {
        detail: error.to_string(),
        model: model_text(data),
    })
}

// the body's model as text, empty when absent or another JSON type
fn model_text(data: &RequestData) -> String {
    match data.get("model") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Number(number)) => number.to_string(),
        Some(Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_)) | None => String::new(),
    }
}
