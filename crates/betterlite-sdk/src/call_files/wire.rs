use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};

use super::CallFile;

pub(crate) const WIRE_EXPECTED: &str = "a file object with filename, content_type and data_base64";

// B10154's request is a JSON map, so a file crosses a generic call as this object under its field.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileWire {
    filename: String,
    content_type: Option<String>,
    data_base64: String,
}

pub(crate) fn file_json(file: CallFile) -> Result<Json, serde_json::Error> {
    let wire = FileWire {
        filename: file.name,
        content_type: file.content_type,
        data_base64: STANDARD.encode(file.bytes),
    };
    serde_json::to_value(wire).and_then(serde_json::from_value)
}

// None for an object that is not this wire, or whose data is not base64.
pub(crate) fn wire_file(object: &JsonObject) -> Option<CallFile> {
    let wire: FileWire = serde_json::to_value(object)
        .and_then(serde_json::from_value)
        .ok()?;
    let bytes = STANDARD.decode(wire.data_base64).ok()?;
    Some(CallFile {
        name: wire.filename,
        content_type: wire.content_type,
        bytes,
    })
}
