use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};

use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};

const UPLOAD: &str = "a file object with filename, content_type and data_base64";

// B10154's request is a JSON map, so a file crosses the generic call as this object under its field.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadWire {
    filename: String,
    content_type: Option<String>,
    data_base64: String,
}

pub(super) fn upload_json(upload: VideoUpload) -> Result<(String, Json), serde_json::Error> {
    let wire = UploadWire {
        filename: upload.filename,
        content_type: upload.content_type,
        data_base64: STANDARD.encode(upload.bytes),
    };
    let file = serde_json::to_value(wire).and_then(serde_json::from_value)?;
    Ok((upload.field, file))
}

// A text in the file's place, such as an input_reference URL, is a plain argument and stays in the map.
pub(super) fn take_upload(
    args: &mut RequestMap,
    field: &'static str,
) -> Result<Option<VideoUpload>, GenericError> {
    let Some(Json::Object(object)) = args.get(field) else {
        return Ok(None);
    };
    let malformed = || {
        GenericError::from(FailureCause::Argument {
            key: field.to_owned(),
            expected: UPLOAD,
        })
    };
    let wire: UploadWire = serde_json::to_value(object)
        .and_then(serde_json::from_value)
        .map_err(|_error| malformed())?;
    let bytes = STANDARD
        .decode(wire.data_base64)
        .map_err(|_error| malformed())?;
    args.shift_remove(field);
    Ok(Some(VideoUpload {
        field: field.to_owned(),
        filename: wire.filename,
        content_type: wire.content_type,
        bytes,
    }))
}
