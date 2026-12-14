use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::mistral_audio::transcription::{OPENAI_PARAMS, TranscriptionRequest};
use betterlite_openai::xai_stt::{FormText, FormValue};
use indexmap::IndexMap;
use std::iter;
use uuid::Uuid;

pub(super) fn multipart<P>(fields: P, file: MultipartPart) -> RequestBody
where
    P: IntoIterator<Item = (String, FormValue)>,
{
    let mut parts = Vec::new();
    for (name, field) in fields {
        let values = match field.form_text() {
            FormText::Scalar(text) => vec![text],
            FormText::Repeated(values) => values,
        };
        for value in values {
            parts.push(MultipartPart {
                name: name.clone(),
                file_name: None,
                content_type: None,
                data: value.into_bytes(),
            });
        }
    }
    parts.push(file);
    RequestBody::Multipart {
        boundary: Uuid::new_v4().simple().to_string(),
        parts,
    }
}

pub(super) fn voxtral(mapped: TranscriptionRequest) -> Result<RequestBody, OperationError> {
    let mut fields: IndexMap<String, FormValue> = convert(mapped.form)?;
    // The JSON map sorts by name, but Voxtral puts the model first and the provider extras last.
    fields.sort_by_key(|name, _| {
        iter::once("model")
            .chain(OPENAI_PARAMS)
            .position(|field| field == name.as_str())
            .unwrap_or(usize::MAX)
    });
    Ok(multipart(
        fields,
        MultipartPart {
            name: "file".to_owned(),
            file_name: Some(mapped.file.filename),
            content_type: Some(mapped.file.content_type),
            data: mapped.file.file_content,
        },
    ))
}
