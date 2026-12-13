use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::xai_stt::{FormText, FormValue};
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
