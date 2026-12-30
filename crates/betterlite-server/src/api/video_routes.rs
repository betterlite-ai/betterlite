use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request};
use axum::http::header::{ALLOW, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{
    JsonObject, RequestBodyError, form_body, normalize_media_type,
};
use betterlite_core::api::request_form::values::PartValue;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::operation::video_generation::Job;
use betterlite_openai::openai_base_config::Object;
use futures_util::FutureExt as _;

use super::vector_file_routes::failure::detail_response;
use super::video_content_remix_routes::processing::run;
use super::video_content_remix_routes::{
    Endpoint, Routes, Startup, VideoServices, WRONG_METHOD, body_hint, buffer, decode, hint,
    prepare,
};
use crate::auth::body_buffering::max_body_bytes;
use crate::error_body::unauthenticated;
use crate::mcp::oauth_routes::body_failure;
use crate::request_form::decode_request_form;

pub(crate) const VIDEOS: &str = "/videos";
pub(crate) const V1_VIDEOS: &str = "/v1/videos";
pub(crate) const VIDEO: &str = "/videos/{video_id}";
pub(crate) const V1_VIDEO: &str = "/v1/videos/{video_id}";
const INPUT_REFERENCE: &str = "input_reference";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum MultipartError {
    #[error(transparent)]
    Body(#[from] RequestBodyError),
    #[error("unexpected upload {0}")]
    Upload(String),
}

pub(crate) fn mount(routes: Arc<Startup>) -> Router {
    // FastAPI registered POST /videos before GET /videos, so a wrong method there names POST
    let collection = get(list)
        .post(create)
        .fallback(|| async { ([(ALLOW, "POST")], detail_response(405, WRONG_METHOD)) });
    let item =
        get(status).fallback(|| async { ([(ALLOW, "GET")], detail_response(405, WRONG_METHOD)) });
    Router::new()
        .route(VIDEOS, collection.clone())
        .route(V1_VIDEOS, collection)
        .route(VIDEO, item.clone())
        .route(V1_VIDEO, item)
        .with_state(routes)
}

async fn create(VideoServices(routes): VideoServices, request: Request) -> Response {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match buffer(body, limit).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let multipart_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|mime| normalize_media_type(mime) == "multipart/form-data");
    let (fields, uploads) = if let Some(mime) = multipart_type {
        match multipart(mime, &bytes) {
            Ok(input) => input,
            Err(MultipartError::Body(error)) => return body_failure(&error),
            Err(error @ MultipartError::Upload(_)) => {
                return detail_response(422, &error.to_string());
            }
        }
    } else {
        match decode(&routes.server, &parts, &bytes) {
            Ok(fields) => (fields, Vec::new()),
            Err(response) => return *response,
        }
    };
    let data = fields.into_iter().collect();
    serve(&routes, &parts, data, (Job::Generation, "", uploads)).await
}

// Decode the form once so the pre-call step and dispatch see the same input_reference.
fn multipart(mime: &str, bytes: &[u8]) -> Result<(JsonObject, Vec<VideoUpload>), MultipartError> {
    let form = decode_request_form(bytes, mime.as_bytes(), &ApiLimits::default())
        .map_err(|_error| RequestBodyError::UndecodedForm)?;
    let mut fields = BTreeMap::new();
    let mut reference = None;
    for part in form.items {
        match part.value {
            PartValue::Text(text) => {
                fields.insert(part.name, text);
            }
            PartValue::Upload(file) if part.name == INPUT_REFERENCE => reference = Some(file),
            PartValue::Upload(_) => return Err(MultipartError::Upload(part.name)),
        }
    }
    let mut uploads = Vec::new();
    if let Some(file) =
        reference.filter(|file| !file.filename.is_empty() || !file.content.is_empty())
    {
        fields.remove(INPUT_REFERENCE);
        uploads.push(VideoUpload {
            field: INPUT_REFERENCE.to_owned(),
            filename: file.filename,
            content_type: file.content_type,
            bytes: file.content,
        });
    }
    Ok((form_body(&fields)?, uploads))
}

async fn list(VideoServices(routes): VideoServices, request: Request) -> Response {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let query = parts.uri.query();
    let mut params = Object::new();
    // dict(request.query_params) keeps the last value of a repeated name
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        params.insert(name.into_owned(), JsonValue::String(value.into_owned()));
    }
    let mut data = Object::new();
    data.insert("query_params".to_owned(), JsonValue::Object(params));
    let mut provider = hint(&parts.headers, query);
    if provider.is_none() {
        let bytes = match buffer(body, limit).await {
            Ok(bytes) => bytes,
            Err(response) => return *response,
        };
        provider = match decode(&routes.server, &parts, &bytes) {
            Ok(fields) => body_hint(&fields),
            Err(response) => return *response,
        };
    }
    if let Some(name) = provider {
        data.insert("custom_llm_provider".to_owned(), JsonValue::String(name));
    }
    serve(&routes, &parts, data, (Job::List, "", Vec::new())).await
}

async fn status(
    VideoServices(routes): VideoServices,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let route = Endpoint::Call(Job::Status);
    match prepare(route, &id, request, &routes.server, routes.resolve.as_ref()).await {
        Ok((parts, data)) => serve(&routes, &parts, data, (Job::Status, &id, Vec::new())).await,
        Err(response) => *response,
    }
}

async fn serve(
    routes: &Routes,
    parts: &Parts,
    data: Object,
    (job, id, uploads): (Job, &str, Vec<VideoUpload>),
) -> Response {
    let Some(key) = parts.extensions.get::<UserAPIKeyAuth>() else {
        return unauthenticated();
    };
    let call = (Endpoint::Call(job), id, uploads);
    run(routes, parts, key, data, call).boxed().await
}

mod tests;
