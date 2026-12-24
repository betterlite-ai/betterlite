use std::time::UNIX_EPOCH;

use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_guardrails::assets::images::ResolvedImage;
use httpdate::fmt_http_date;
use tokio::fs;
use tower::ServiceExt as _;
use tower_http::services::ServeFile;

pub(super) async fn serve(mut request: Request, image: ResolvedImage) -> Response {
    let Ok(metadata) = fs::metadata(&image.path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(modified) = metadata.modified() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // httpdate and ServeFile both require a year between 1970 and 9999.
    let Ok(age) = modified.duration_since(UNIX_EPOCH) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !(0..253_402_300_800).contains(&age.as_secs()) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let nanos = age.as_nanos();
    let Ok(tag) = HeaderValue::try_from(format!("\"{nanos}-{}\"", metadata.len())) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // These are standalone FileResponses, so only If-Range participates in conditional requests.
    let headers = request.headers_mut();
    headers.remove(header::IF_MODIFIED_SINCE);
    headers.remove(header::IF_UNMODIFIED_SINCE);
    if let Some(condition) = headers.get(header::IF_RANGE)
        && condition != tag
        && condition.as_bytes() != fmt_http_date(modified).as_bytes()
    {
        headers.remove(header::RANGE);
    }
    let Ok(served) = ServeFile::new(image.path).oneshot(request).await;
    let mut response = served.into_response();
    let outgoing = response.headers_mut();
    outgoing.insert(header::ETAG, tag);
    outgoing.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(image.media_type),
    );
    response
}
