use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::file_type_records::UploadUrlLocation;
use indexmap::IndexMap;

use crate::api::api_boundaries::ApiLimits;
use crate::api::file_http_upload::decoder::{
    LocatedUpload, decode_file_upload_location, upload_url_from_headers,
};
use crate::api::file_http_upload::error::{UploadError, failure_facts};
use crate::api::file_http_upload::plan::TwoStepPlan;
use crate::api::vector_store_http_write::error::handle_error;

// The resolved second-request target: the URL and the initial body the transform may read
pub(super) struct UploadTarget {
    pub(super) url: String,
    pub(super) data: Option<IndexMap<String, Json>>,
}

// The headers location is the default and reads no key; a missing URL is the ValueError the two-step converts
pub(super) fn located_upload(
    response: &UpstreamResponse,
    plan: &TwoStepPlan,
    limits: ApiLimits,
) -> Result<UploadTarget, UploadError> {
    let located = match plan.url_location {
        Some(UploadUrlLocation::Body) => decode_file_upload_location(
            &response.body,
            UploadUrlLocation::Body,
            plan.url_key.as_deref().unwrap_or("upload_url"),
            limits,
        )?,
        Some(UploadUrlLocation::Headers) | None => LocatedUpload {
            url: upload_url_from_headers(&response.headers),
            data: None,
        },
    };
    let Some(url) = located.url else {
        let facts = failure_facts(
            Some(String::from(
                "Failed to get upload URL from initial request",
            )),
            String::new(),
        );
        return Err(UploadError::Provider(handle_error(&facts, None)));
    };
    Ok(UploadTarget {
        url,
        data: located.data,
    })
}
