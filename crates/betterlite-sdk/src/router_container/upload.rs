use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_core::api::container_router_calls::types::ContainerSdkError;
use betterlite_models::decisions::Json;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_prompts::media_metadata::{FileBody, FileData, extract_file_data};
use indexmap::IndexMap;
use serde::Deserialize;

use super::keys::{CONTENT_TYPE, DATA_BASE64, FILE, FILENAME, UPLOAD};
use crate::call_setup::RequestMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadWire {
    filename: Option<String>,
    content_type: Option<String>,
    data_base64: String,
}

fn refused() -> ContainerSdkError {
    ContainerSdkError::Argument {
        key: String::from(FILE),
        expected: UPLOAD,
    }
}

// a JSON map cannot hold raw bytes, so the upload crosses the generic call as base64 and the executor turns it back
pub(super) fn put_upload(
    map: &mut RequestMap,
    upload: &ContainerFileUpload,
) -> Result<(), ContainerSdkError> {
    let extracted = extract_file_data(&upload.file_data).map_err(|_error| refused())?;
    let mut wire = IndexMap::new();
    wire.insert(
        String::from(FILENAME),
        extracted.filename.map_or(Json::Null, Json::Text),
    );
    wire.insert(
        String::from(CONTENT_TYPE),
        Json::Text(extracted.content_type),
    );
    wire.insert(
        String::from(DATA_BASE64),
        Json::Text(STANDARD.encode(extracted.content)),
    );
    map.insert(String::from(FILE), Json::Object(wire));
    Ok(())
}

pub(super) fn take_upload(
    map: &mut RequestMap,
) -> Result<Option<ContainerFileUpload>, ContainerSdkError> {
    let Some(value) = map.shift_remove(FILE) else {
        return Ok(None);
    };
    let encoded = serde_json::to_value(&value).map_err(|_error| refused())?;
    let wire: UploadWire = serde_json::from_value(encoded).map_err(|_error| refused())?;
    let content = STANDARD
        .decode(wire.data_base64)
        .map_err(|_error| refused())?;
    Ok(Some(ContainerFileUpload {
        file_data: FileData::Tuple3 {
            filename: wire.filename,
            content: FileBody::Bytes(content),
            content_type: wire.content_type,
        },
    }))
}
