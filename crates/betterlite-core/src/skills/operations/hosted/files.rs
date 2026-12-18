use super::field_error;
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::skills::operations::{SkillUpload, SkillUploadType};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_models::decisions::Json;
struct DecodedUpload {
    name: String,
    content: Vec<u8>,
    file_type: Option<Option<String>>,
}
pub(super) fn upload_views(decoded: &[DecodedUpload]) -> Vec<SkillUpload<'_>> {
    decoded
        .iter()
        .map(|item| SkillUpload {
            file_name: &item.name,
            content: &item.content,
            file_type: match &item.file_type {
                None => SkillUploadType::Defaulted,
                Some(given) => SkillUploadType::Given(given.as_deref()),
            },
        })
        .collect()
}
pub(super) fn decode_uploads(items: &[Json]) -> Result<Vec<DecodedUpload>, SkillsHandlerError> {
    items
        .iter()
        .map(decode_upload)
        .collect::<Result<Vec<_>, _>>()
}
fn decode_upload(item: &Json) -> Result<DecodedUpload, SkillsHandlerError> {
    let Json::List(entries) = item else {
        return Err(field_error("files"));
    };
    let mut parts = entries.iter();
    let (Some(Json::Text(name)), Some(Json::Text(encoded))) = (parts.next(), parts.next()) else {
        return Err(field_error("files"));
    };
    // LiteLLM reads only the first two entries, using the third as the MIME type when present
    let file_type = match parts.next() {
        None => None,
        Some(Json::Null) => Some(None),
        Some(Json::Text(text)) => Some(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(field_error("files"));
        }
    };
    let content = STANDARD
        .decode(encoded)
        .map_err(|_invalid| field_error("files"))?;
    Ok(DecodedUpload {
        name: name.clone(),
        content,
        file_type,
    })
}
