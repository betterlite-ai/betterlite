use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::api::batch_list_route::BatchListQuery;
use betterlite_core::api::request_body::{DecodedJson, RequestBodyError};
use betterlite_models::model_registration::JsonObject;

use super::BatchListRouteState;
use super::response;
use super::response::validation_failure;
use crate::api::request_body::decode_request_body;

pub(super) async fn request_body(
    state: &BatchListRouteState,
    request: Request,
) -> Result<JsonObject, Box<Response>> {
    let bytes = to_bytes(request.into_body(), state.limits.max_json_bytes)
        .await
        .map_err(|_error| {
            Box::new(crate::api::genai_routes::error::request_body_failure(
                &RequestBodyError::InvalidJson,
            ))
        })?;
    let decoded = decode_request_body(&bytes, &state.limits).map_err(|error| {
        Box::new(crate::api::genai_routes::error::request_body_failure(
            &error,
        ))
    })?;
    match decoded {
        DecodedJson::Parsed { body, .. } => {
            let json = serde_json::to_string(&body).map_err(|_error| {
                Box::new(crate::api::genai_routes::error::request_body_failure(
                    &RequestBodyError::InvalidJson,
                ))
            })?;
            serde_json::from_str::<JsonObject>(&json).map_err(|_error| {
                Box::new(crate::api::genai_routes::error::request_body_failure(
                    &RequestBodyError::InvalidJson,
                ))
            })
        }
        DecodedJson::Unreadable(_) => Err(Box::new(
            crate::api::genai_routes::error::request_body_failure(&RequestBodyError::InvalidJson),
        )),
    }
}

pub(super) fn query_params(raw: Option<&str>) -> Result<BatchListQuery, Response> {
    let mut query = BatchListQuery::default();
    for (name, value) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        match name.as_ref() {
            "model" => query.model = Some(value.into_owned()),
            "provider" => query.provider = Some(value.into_owned()),
            "target_model_names" => query.target_model_names = Some(value.into_owned()),
            "custom_llm_provider" => query.custom_llm_provider = Some(value.into_owned()),
            "after" => query.after = Some(value.into_owned()),
            "limit" => {
                query.limit = Some(value.parse::<i64>().map_err(|_error| {
                    validation_failure(
                        "query",
                        "limit",
                        "int_parsing",
                        "Input should be a valid integer",
                    )
                })?);
            }
            _other => {}
        }
    }
    Ok(query)
}

pub(super) fn header_text(headers: &HeaderMap, name: &'static str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
