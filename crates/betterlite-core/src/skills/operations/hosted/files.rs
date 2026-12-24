use super::field_error;
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::skills::operations::{SkillUpload, SkillUploadType};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_models::decisions::Json;
pub(super) struct DecodedUpload<'request> {
    name: &'request str,
    content: Vec<u8>,
    file_type: SkillUploadType<'request>,
}
pub(super) fn upload_views<'view>(
    decoded: &'view [DecodedUpload<'view>],
) -> Vec<SkillUpload<'view>> {
    decoded
        .iter()
        .map(|item| SkillUpload {
            file_name: item.name,
            content: &item.content,
            file_type: item.file_type,
        })
        .collect()
}
pub(super) fn decode_uploads(items: &[Json]) -> Result<Vec<DecodedUpload<'_>>, SkillsHandlerError> {
    items
        .iter()
        .map(decode_upload)
        .collect::<Result<Vec<_>, _>>()
}
fn decode_upload(item: &Json) -> Result<DecodedUpload<'_>, SkillsHandlerError> {
    let Json::List(entries) = item else {
        return Err(field_error("files"));
    };
    let mut parts = entries.iter();
    let (Some(Json::Text(name)), Some(Json::Text(encoded))) = (parts.next(), parts.next()) else {
        return Err(field_error("files"));
    };
    // LiteLLM reads only the first two entries, using the third as the MIME type when present
    let file_type = match parts.next() {
        None => SkillUploadType::Defaulted,
        Some(Json::Null) => SkillUploadType::Given(None),
        Some(Json::Text(text)) => SkillUploadType::Given(Some(text.as_str())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(field_error("files"));
        }
    };
    let content = STANDARD
        .decode(encoded)
        .map_err(|_invalid| field_error("files"))?;
    Ok(DecodedUpload {
        name: name.as_str(),
        content,
        file_type,
    })
}
