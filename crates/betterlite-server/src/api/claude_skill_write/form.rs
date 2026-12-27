use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_skill_write::ClaudeSkillWriteInput;
use betterlite_core::api::request_body::{MediaTypeKind, classify_media_type};
use betterlite_core::api::request_form::convert::{
    FileDataValue, FileTuple, convert_uploads_to_file_data,
};
use betterlite_core::api::request_form::values::{FormValue, get_form_data};
use betterlite_models::decisions::Json;
use betterlite_server_base::request_form::decode_request_form;
use serde_json::Number;

use super::error::WriteError;
use crate::app::inference::skill_calls::{Blobs, SkillArgs};

pub(super) fn decode(
    bytes: &[u8],
    content_type: &str,
    limits: &ApiLimits,
) -> Result<(ClaudeSkillWriteInput, Blobs), WriteError> {
    // Starlette's request.form returns an empty mapping for other media types.
    if classify_media_type(content_type) != MediaTypeKind::Form {
        return Ok((ClaudeSkillWriteInput::default(), Vec::new()));
    }
    let parts = decode_request_form(bytes, content_type.as_bytes(), limits)?;
    let data = convert_uploads_to_file_data(&get_form_data(&parts)?)?;
    let mut fields = SkillArgs::new();
    let mut blobs = Vec::new();
    for (name, value) in data {
        let field = match value {
            FileDataValue::Files(files) => Json::List(
                files
                    .into_iter()
                    .map(|file| marker(file, &mut blobs))
                    .collect(),
            ),
            FileDataValue::Unchanged(raw) => scalar(raw, &name)?,
        };
        fields.insert(name, field);
    }
    let input = serde_json::from_value(serde_json::to_value(fields)?).map_err(WriteError::Field)?;
    Ok((input, blobs))
}

fn scalar(value: FormValue, name: &str) -> Result<Json, WriteError> {
    match value {
        FormValue::Text(text) => Ok(Json::Text(text)),
        FormValue::Number(number) => Ok(Json::Number(number)),
        FormValue::Other(json) => Ok(json),
        FormValue::List(items) => items
            .into_iter()
            .map(|item| scalar(item, name))
            .collect::<Result<_, _>>()
            .map(Json::List),
        FormValue::Upload(_) | FormValue::NonFinite(_) => {
            Err(WriteError::InvalidForm(name.to_owned()))
        }
    }
}

fn marker(file: FileTuple, blobs: &mut Blobs) -> Json {
    let mut entry = SkillArgs::new();
    entry.insert("name".to_owned(), Json::Text(file.filename));
    entry.insert("blob".to_owned(), Json::Number(Number::from(blobs.len())));
    if let Some(mime) = file.content_type {
        entry.insert("content_type".to_owned(), Json::Text(mime));
    }
    blobs.push(file.content);
    Json::Object(SkillArgs::from([("$file".to_owned(), Json::Object(entry))]))
}
