use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request};
use axum::http::header::ALLOW;
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::api::request_form::values::PartValue;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::operation::video_generation::Job;
use betterlite_openai::openai_base_config::Object;

use super::vector_file_routes::failure::detail_response;
use super::video_content_remix_routes::processing::run;
use super::video_content_remix_routes::{
    Endpoint, Routes, Startup, VideoServices, WRONG_METHOD, body_hint, buffer, decode, hint,
    prepare,
};
use crate::auth::body_buffering::max_body_bytes;
use crate::error_body::unauthenticated;
use crate::mcp::oauth_routes::body_failure;
use crate::request_form::{RequestFormError, decode_request_form};

pub(crate) const VIDEOS: &str = "/videos";
pub(crate) const V1_VIDEOS: &str = "/v1/videos";
pub(crate) const VIDEO: &str = "/videos/{video_id}";
pub(crate) const V1_VIDEO: &str = "/v1/videos/{video_id}";
const INPUT_REFERENCE: &str = "input_reference";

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
    let fields = match decode(&routes.server, &parts, &bytes) {
        Ok(fields) => fields,
        Err(response) => return *response,
    };
    let uploads = match reference(&parts, &bytes) {
        Ok(uploads) => uploads,
        Err(response) => return *response,
    };
    let data = fields.into_iter().collect();
    serve(&routes, &parts, data, (Job::Generation, "", uploads)).await
}

// FastAPI's input_reference file: the last file part of that name, and none when it is an empty file input
fn reference(parts: &Parts, bytes: &[u8]) -> Result<Vec<VideoUpload>, Box<Response>> {
    let Some(content_type) = parts.headers.get("content-type") else {
        return Ok(Vec::new());
    };
    // Starlette parses files from multipart/form-data alone, so any other body has no upload
    let media = content_type
        .to_str()
        .ok()
        .and_then(|text| text.split(';').next())
        .map(|kind| kind.trim().to_ascii_lowercase());
    if media.as_deref() != Some("multipart/form-data") {
        return Ok(Vec::new());
    }
    let form = decode_request_form(bytes, content_type.as_bytes(), &ApiLimits::default())
        .map_err(|error| Box::new(body_failure(&form_failure(error))))?;
    let mut upload = None;
    for part in form.items {
        if part.name != INPUT_REFERENCE {
            continue;
        }
        if let PartValue::Upload(file) = part.value {
            let empty = file.filename.is_empty() && file.content.is_empty();
            upload = (!empty).then(|| VideoUpload {
                field: part.name,
                filename: file.filename,
                content_type: file.content_type,
                bytes: file.content,
            });
        }
    }
    Ok(upload.into_iter().collect())
}

// B1100's reader already accepted this body, so a second decode can only fail on what that reader also refuses
fn form_failure(error: RequestFormError) -> RequestBodyError {
    match error {
        RequestFormError::RequestBody(reason) => reason,
        RequestFormError::BodyTooLarge
        | RequestFormError::TooManyParts
        | RequestFormError::ContentType
        | RequestFormError::InvalidBody
        | RequestFormError::MissingName
        | RequestFormError::UnsupportedContentType(_) => RequestBodyError::UndecodedForm,
    }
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
    let provider = match hint(&parts.headers, query) {
        Some(name) => Some(name),
        None => {
            let bytes = match buffer(body, limit).await {
                Ok(bytes) => bytes,
                Err(response) => return *response,
            };
            match decode(&routes.server, &parts, &bytes) {
                Ok(fields) => body_hint(&fields),
                Err(response) => return *response,
            }
        }
    };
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
    Box::pin(run(routes, parts, key, data, call)).await
}

mod tests;
