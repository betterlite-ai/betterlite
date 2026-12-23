use std::num::IntErrorKind;
use std::str;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RangeError {
    #[error("Malformed range header.")]
    Malformed,
    #[error("Only support bytes range")]
    Units,
    #[error("Range header: range must be requested")]
    Empty,
    #[error("Range header: start must be less than end")]
    Reversed,
    #[error("unsatisfiable range for {size} bytes")]
    Outside { size: u64 },
}

impl IntoResponse for RangeError {
    fn into_response(self) -> Response {
        if let Self::Outside { size } = self {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
                "",
            )
                .into_response();
        }
        (StatusCode::BAD_REQUEST, self.to_string()).into_response()
    }
}

pub(super) fn prepare(headers: &mut HeaderMap, size: u64) -> Result<(), RangeError> {
    if let Some(raw) = headers.remove(header::RANGE)
        && let Some(value) = normalize(raw.as_bytes(), size)?
    {
        headers.insert(header::RANGE, value);
    }
    Ok(())
}

// StaticFiles ignores invalid members and excessive lists. ServeDir needs a single closed interval.
pub fn normalize(input: &[u8], size: u64) -> Result<Option<HeaderValue>, RangeError> {
    let raw = str::from_utf8(input).map_err(|_error| RangeError::Malformed)?;
    let (unit, list) = raw.split_once('=').ok_or(RangeError::Malformed)?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeError::Units);
    }
    if list.split(',').nth(100).is_some() {
        return Ok(None);
    }
    let mut spans: Vec<_> = list
        .split(',')
        .filter_map(|part| bounds(part, size))
        .collect();
    if spans.iter().any(|&(start, _)| start >= size) {
        return Err(RangeError::Outside { size });
    }
    if spans.iter().any(|&(start, end)| start > end) {
        return Err(RangeError::Reversed);
    }
    spans.sort_unstable();
    let mut ordered = spans.into_iter();
    let (start, mut end) = ordered.next().ok_or(RangeError::Empty)?;
    for (next, finish) in ordered {
        if next > end.saturating_add(1) {
            return Err(RangeError::Outside { size });
        }
        end = end.max(finish);
    }
    HeaderValue::try_from(format!("bytes={start}-{end}"))
        .map(Some)
        .map_err(|_error| RangeError::Malformed)
}

fn bounds(part: &str, size: u64) -> Option<(u64, u64)> {
    let (first, second) = part.split_once('-')?;
    let last = size.saturating_sub(1);
    match (first.trim(), second.trim()) {
        ("", suffix) => Some((size.saturating_sub(offset(suffix)?), last)),
        (start, "") => Some((offset(start)?, last)),
        (start, end) => Some((offset(start)?, offset(end)?.min(last))),
    }
}

fn offset(value: &str) -> Option<u64> {
    match value.parse::<u64>() {
        Ok(number) => Some(number),
        Err(error) if error.kind() == &IntErrorKind::PosOverflow => Some(u64::MAX),
        Err(_) => None,
    }
}
