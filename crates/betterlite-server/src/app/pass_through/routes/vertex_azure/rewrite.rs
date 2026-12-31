use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE, InvalidHeaderValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{JsonObject, ParsedBody, RequestBodyInput};
use betterlite_core::api::request_form::values::{FormPart, FormParts, PartValue};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http::proxy::transport_error::TransportError;
use uuid::Uuid;

const COLLECTION: &str = "collectionName";

#[derive(Clone, Copy)]
pub(super) struct RewriteFailed;

#[derive(Debug, thiserror::Error)]
pub(super) enum RewriteError {
    #[error("missing authorized multipart collection")]
    MissingCollection,
    #[error("invalid multipart body")]
    Multipart(#[source] Box<TransportError>),
    #[error("invalid content type")]
    Header(#[from] InvalidHeaderValue),
    #[error("invalid JSON body")]
    Json(#[from] serde_json::Error),
}

pub(super) fn apply(request: &mut Request, body: &JsonObject) -> Result<(), RewriteError> {
    let (media, bytes) = if let Some(form) = request.extensions_mut().remove::<FormParts>() {
        let name = body
            .get(COLLECTION)
            .and_then(JsonValue::as_str)
            .ok_or(RewriteError::MissingCollection)?;
        let parts = authorized_parts(form, name)?;
        let boundary = Uuid::new_v4().simple().to_string();
        let media = format!("multipart/form-data; boundary={boundary}");
        let bytes =
            encode(&boundary, &parts).map_err(|error| RewriteError::Multipart(Box::new(error)))?;
        (media, bytes)
    } else {
        ("application/json".to_owned(), serde_json::to_vec(body)?)
    };
    let header = HeaderValue::from_str(&media)?;
    if let Some(input) = request.extensions_mut().get_mut::<RequestBodyInput>() {
        input.body.clone_from(&bytes);
        input.cached_body = Some(ParsedBody::from_client_body(body.clone()));
        input.form_fields = None;
        input
            .headers
            .insert(CONTENT_TYPE.as_str().to_owned(), media);
        input.headers.remove(CONTENT_LENGTH.as_str());
    }
    request.headers_mut().remove(CONTENT_LENGTH);
    request.headers_mut().insert(CONTENT_TYPE, header);
    *request.body_mut() = Body::from(bytes);
    Ok(())
}

// The last scalar selected the authorized index. Do not let an earlier name override it at the provider.
fn authorized_parts(form: FormParts, name: &str) -> Result<Vec<MultipartPart>, RewriteError> {
    let selected = form
        .items
        .iter()
        .rposition(|part| part.name == COLLECTION)
        .ok_or(RewriteError::MissingCollection)?;
    let mut parts = Vec::with_capacity(form.items.len());
    for (index, mut part) in form.items.into_iter().enumerate() {
        if index == selected {
            part.value = PartValue::Text(name.to_owned());
        } else if matches!(part.name.as_str(), COLLECTION | "collectionName[]") {
            continue;
        }
        parts.push(wire_part(part));
    }
    Ok(parts)
}

fn wire_part(part: FormPart) -> MultipartPart {
    let (file_name, content_type, data) = match part.value {
        PartValue::Text(text) => (None, None, text.into_bytes()),
        PartValue::Upload(file) => (Some(file.filename), file.content_type, file.content),
    };
    MultipartPart {
        name: part.name,
        file_name,
        content_type,
        data,
    }
}
