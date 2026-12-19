use std::ffi::OsStr;
use std::fs::Metadata;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use httpdate::fmt_http_date;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use tower::ServiceExt as _;
use tower_http::services::ServeDir;

use super::ranges;

pub(super) struct File {
    pub(super) path: PathBuf,
    pub(super) metadata: Metadata,
    pub(super) index: bool,
    pub(super) missing: bool,
}

#[derive(Serialize)]
struct Detail {
    detail: &'static str,
}

pub(super) fn detail(status: StatusCode) -> Response {
    (
        status,
        Json(Detail {
            detail: status.canonical_reason().unwrap_or_default(),
        }),
    )
        .into_response()
}

pub(super) async fn stream(mut request: Request, file: File) -> Response {
    let Some(name) = file.path.file_name().and_then(OsStr::to_str) else {
        return detail(StatusCode::NOT_FOUND);
    };
    let Some(directory) = file.path.parent() else {
        return detail(StatusCode::NOT_FOUND);
    };
    // ServeDir decodes once. Give it only the resolved basename, even for an index or symlink.
    let encoded = utf8_percent_encode(name, NON_ALPHANUMERIC);
    let Ok(uri) = format!("/{encoded}").parse::<Uri>() else {
        return detail(StatusCode::NOT_FOUND);
    };
    *request.uri_mut() = uri;
    let Ok(modified) = file.metadata.modified() else {
        return detail(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let Some((tag, date)) = validators(modified, file.metadata.len()) else {
        return detail(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let Ok(value) = HeaderValue::from_str(&tag) else {
        return detail(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if cached(request.headers_mut(), &tag, &date, file.missing) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, value)]).into_response();
    }
    let range = ranges::prepare(request.headers_mut(), file.metadata.len());
    let service = ServeDir::new(directory).append_index_html_on_directories(false);
    let Ok(served) = service.oneshot(request).await;
    // If-Modified-Since takes precedence over errors from a Range the client no longer needs.
    if let Err(error) = range
        && served.status() != StatusCode::NOT_MODIFIED
    {
        return error.into_response();
    }
    let mut response = served.map(Body::new);
    adapt(&mut response, value, file.missing);
    response
}

pub(super) fn validators(modified: SystemTime, size: u64) -> Option<(String, String)> {
    let age = modified.duration_since(UNIX_EPOCH).ok()?;
    // httpdate and ServeDir can only format years 1970 through 9999.
    if age.as_secs() >= 253_402_300_800 {
        return None;
    }
    let nanos = age.as_nanos();
    Some((format!("\"{nanos:x}-{size:x}\""), fmt_http_date(modified)))
}

fn cached(headers: &mut HeaderMap, tag: &str, modified: &str, missing: bool) -> bool {
    headers.remove(header::IF_UNMODIFIED_SINCE);
    if missing {
        headers.remove(header::RANGE);
        headers.remove(header::IF_MODIFIED_SINCE);
        return false;
    }
    if headers
        .get(header::IF_RANGE)
        .is_some_and(|condition| condition != tag && condition != modified)
    {
        headers.remove(header::RANGE);
    }
    let Some(condition) = headers.remove(header::IF_NONE_MATCH) else {
        return false;
    };
    headers.remove(header::IF_MODIFIED_SINCE);
    let Ok(tags) = condition.to_str() else {
        return false;
    };
    tags.trim() == "*"
        || tags.split(',').any(|entry| {
            let trimmed = entry.trim();
            trimmed.strip_prefix("W/").unwrap_or(trimmed) == tag
        })
}

fn adapt(response: &mut Response, tag: HeaderValue, missing: bool) {
    if missing {
        *response.status_mut() = StatusCode::NOT_FOUND;
    }
    let headers = response.headers_mut();
    headers.insert(header::ETAG, tag);
    let Some(value) = headers.get_mut(header::CONTENT_TYPE) else {
        return;
    };
    if let Ok(mime) = value.to_str() {
        let media = match mime {
            "application/javascript" => "text/javascript",
            "image/x-icon" => {
                *value = HeaderValue::from_static("image/vnd.microsoft.icon");
                return;
            }
            text if text.starts_with("text/") => text,
            _ => return,
        };
        if let Ok(with_charset) = HeaderValue::from_str(&format!("{media}; charset=utf-8")) {
            *value = with_charset;
        }
    }
}
