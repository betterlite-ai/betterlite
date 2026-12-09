use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::{FormParts, PartValue};
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use crate::api::vector_file_routes::failure::detail_response;

const IMAGE_FIELD: &str = "image";
const IMAGE_ARRAY_FIELD: &str = "image[]";
const MASK_FIELD: &str = "mask";
const MASK_ARRAY_FIELD: &str = "mask[]";

#[derive(Default)]
pub(super) struct Uploads {
    pub(super) image: Vec<ImageEditFile>,
    pub(super) mask: Vec<ImageEditFile>,
    texts: IndexMap<String, String>,
}

enum UploadField {
    Image,
    Mask,
}

impl UploadField {
    fn name(self) -> &'static str {
        match self {
            Self::Image => IMAGE_FIELD,
            Self::Mask => MASK_FIELD,
        }
    }
}

fn upload_field(name: &str) -> Option<UploadField> {
    match name {
        IMAGE_FIELD | IMAGE_ARRAY_FIELD => Some(UploadField::Image),
        MASK_FIELD | MASK_ARRAY_FIELD => Some(UploadField::Mask),
        _other => None,
    }
}

// the same two spellings are the same declared field, so supplying both is refused before the form is processed
pub(super) fn parse_form(parts: &FormParts) -> Result<Uploads, Box<Response>> {
    let image_plain = parts.items.iter().any(|part| part.name == IMAGE_FIELD);
    let image_array = parts
        .items
        .iter()
        .any(|part| part.name == IMAGE_ARRAY_FIELD);
    let mask_plain = parts.items.iter().any(|part| part.name == MASK_FIELD);
    let mask_array = parts.items.iter().any(|part| part.name == MASK_ARRAY_FIELD);
    if image_plain && image_array {
        return Err(Box::new(detail_response(
            422,
            "Cannot specify both 'image' and 'image[]'",
        )));
    }
    if mask_plain && mask_array {
        return Err(Box::new(detail_response(
            422,
            "Cannot specify both 'mask' and 'mask[]'",
        )));
    }
    let mut uploads = Uploads::default();
    for part in &parts.items {
        match (&part.name, &part.value) {
            (name, PartValue::Text(text)) => match upload_field(name) {
                Some(field) => {
                    let field_name = field.name();
                    return Err(Box::new(detail_response(
                        422,
                        &format!(
                            "'{field_name}' must be provided as a multipart file upload, not a string."
                        ),
                    )));
                }
                None => {
                    uploads.texts.insert(name.clone(), text.clone());
                }
            },
            (name, PartValue::Upload(upload)) => match upload_field(name) {
                // the proxy hands the SDK io.BytesIO buffers, which upload under the SDK's own names
                Some(UploadField::Image) => uploads.image.push(ImageEditFile {
                    content: upload.content.clone(),
                    name: None,
                }),
                Some(UploadField::Mask) => uploads.mask.push(ImageEditFile {
                    content: upload.content.clone(),
                    name: None,
                }),
                None => {}
            },
        }
    }
    Ok(uploads)
}

pub(super) fn edit_data(uploads: &Uploads, call_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    for (name, text) in &uploads.texts {
        let value = if name == "n" {
            numeric_value(text)
        } else {
            JsonValue::String(text.clone())
        };
        data.insert(name.clone(), value);
    }
    // prompt exists in data for models that do not require it
    if !data.contains_key("prompt") {
        data.insert(String::from("prompt"), JsonValue::Null);
    }
    data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(call_id.to_owned()),
    );
    data
}

fn numeric_value(text: &str) -> JsonValue {
    text.parse::<i64>()
        .map_or_else(|_error| JsonValue::String(text.to_owned()), JsonValue::from)
}

pub(super) fn upload_list(files: &[ImageEditFile]) -> Option<Vec<ImageEditFile>> {
    if files.is_empty() {
        return None;
    }
    Some(files.to_vec())
}

pub(super) fn prompt_of(data: &JsonMap) -> Option<String> {
    data.get("prompt")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}
