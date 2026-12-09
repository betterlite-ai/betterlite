use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use betterlite_db::daily_activity_contracts::{DailyActivityScope, ExportType};

use crate::daily_activity_export::FileFormat;
use crate::daily_activity_export::error::ExportError;
use crate::daily_activity_export::filename;
use crate::daily_activity_scopes::resolvers::Entity;

// The 200 headers: media type, no-store, and the attachment's file name from the resolved scope.
pub(super) fn export_headers(
    entity: Entity,
    scope: &DailyActivityScope,
    export_type: ExportType,
    file_format: FileFormat,
) -> Result<HeaderMap, ExportError> {
    let dates = scope.as_ref();
    let disposition = filename::content_disposition(
        entity,
        &dates.start_date,
        &dates.end_date,
        export_type,
        file_format,
    )
    .map_err(|error| ExportError::failed(error.to_string()))?;
    let disposition = HeaderValue::from_str(&disposition)
        .map_err(|error| ExportError::failed(error.to_string()))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(file_format.media_type()),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(CONTENT_DISPOSITION, disposition);
    Ok(headers)
}
