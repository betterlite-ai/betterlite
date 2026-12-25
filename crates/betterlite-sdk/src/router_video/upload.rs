use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_models::decisions::Json;

use crate::call_files::CallFile;
use crate::call_files::wire::{WIRE_EXPECTED, file_json, wire_file};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};

pub(super) fn upload_json(upload: VideoUpload) -> Result<(String, Json), serde_json::Error> {
    let file = CallFile {
        name: upload.filename,
        content_type: upload.content_type,
        bytes: upload.bytes,
    };
    Ok((upload.field, file_json(file)?))
}

// A text in the file's place, such as an input_reference URL, is a plain argument and stays in the map.
pub(super) fn take_upload(
    args: &mut RequestMap,
    field: &'static str,
) -> Result<Option<VideoUpload>, GenericError> {
    let Some(Json::Object(object)) = args.get(field) else {
        return Ok(None);
    };
    let file = wire_file(object).ok_or_else(|| {
        GenericError::from(FailureCause::Argument {
            key: field.to_owned(),
            expected: WIRE_EXPECTED,
        })
    })?;
    args.shift_remove(field);
    Ok(Some(VideoUpload {
        field: field.to_owned(),
        filename: file.name,
        content_type: file.content_type,
        bytes: file.bytes,
    }))
}
