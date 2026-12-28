use super::super::{field_parts, json_body, media_part};
use super::{Built, WireResult};
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_http::proxy::multipart::MultipartPart as HttpPart;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::character::CharacterPart;
use betterlite_openai::video_edits::edit::VideoEdit;
use http::Method;

pub(super) fn media_reference<'source>(
    upload: Option<&'source VideoUpload>,
    text: Option<&'source str>,
) -> Option<MediaBody<'source>> {
    match (upload, text) {
        (Some(file), _) => Some(MediaBody::Bytes(&file.bytes)),
        (None, Some(value)) => Some(MediaBody::Text(value)),
        (None, None) => None,
    }
}

pub(super) fn character_parts(
    parts: Vec<CharacterPart<'_>>,
    upload: Option<&VideoUpload>,
) -> WireResult<Vec<HttpPart>> {
    parts
        .into_iter()
        .map(|part| match part {
            CharacterPart::Text { field, text } => Ok(HttpPart {
                name: field.to_owned(),
                file_name: None,
                content_type: None,
                data: text.as_bytes().to_vec(),
            }),
            CharacterPart::File(file) => media_part(file, upload),
        })
        .collect()
}

pub(super) fn edit_body(
    form: VideoEdit<'_>,
    upload: Option<&VideoUpload>,
    boundary: String,
    query: Vec<(String, String)>,
) -> WireResult<Built> {
    let body = match form.files {
        Some(part) => {
            let mut parts = field_parts(&form.body)?;
            parts.push(media_part(part, upload)?);
            RequestBody::Multipart { boundary, parts }
        }
        None => json_body(&form.body)?,
    };
    Ok((Method::POST, form.url, query, body))
}
