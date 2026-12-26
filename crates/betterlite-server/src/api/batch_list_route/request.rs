use super::response::{body_failure, validation_failure};
use crate::request_body::decode_request_body;
use axum::body::Body;
use axum::body::to_bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_list_route::BatchListQuery;
use betterlite_core::api::request_body::{DecodedJson, RequestBodyError};
use serde::de::DeserializeOwned;
// _read_request_body over the shared decoder; the create route reads its body the same way
pub(crate) async fn request_body<Target>(
    limits: &ApiLimits,
    body: Body,
) -> Result<Target, Box<Response>>
where
    Target: DeserializeOwned,
{
    let bytes = to_bytes(body, limits.max_json_bytes)
        .await
        .map_err(|_error| Box::new(body_failure(&RequestBodyError::InvalidJson)))?;
    let decoded =
        decode_request_body(&bytes, limits).map_err(|error| Box::new(body_failure(&error)))?;
    match decoded {
        DecodedJson::Parsed { body: parsed, .. } => {
            let json = serde_json::to_string(&parsed)
                .map_err(|_error| Box::new(body_failure(&RequestBodyError::InvalidJson)))?;
            serde_json::from_str::<Target>(&json)
                .map_err(|_error| Box::new(body_failure(&RequestBodyError::InvalidJson)))
        }
        DecodedJson::Unreadable(_) => Err(Box::new(body_failure(&RequestBodyError::InvalidJson))),
    }
}
pub(super) fn query_params(raw: Option<&str>) -> Result<BatchListQuery, Box<Response>> {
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
                    Box::new(validation_failure(
                        "query",
                        "limit",
                        "int_parsing",
                        "Input should be a valid integer",
                    ))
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
