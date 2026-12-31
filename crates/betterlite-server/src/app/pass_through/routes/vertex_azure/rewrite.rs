use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{
    JsonObject, MediaTypeKind, ParsedBody, RequestBodyInput, classify_media_type,
};
use betterlite_core::api::request_form::values::{FormParts, PartValue};

const COLLECTION: &str = "collectionName";

#[derive(Clone, Copy)]
pub(super) struct RewriteFailed;

#[derive(Clone)]
pub(super) struct Authorized {
    pub(super) parsed: JsonObject,
    pub(super) form: Option<FormParts>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RewriteError {
    #[error("missing authorized multipart collection")]
    MissingCollection,
}

pub(super) fn apply(request: &mut Request, body: &JsonObject) -> Result<(), RewriteError> {
    let form = request
        .extensions_mut()
        .remove::<FormParts>()
        .map(|parts| authorized_parts(parts, body))
        .transpose()?;
    // The factory still reads the client's JSON envelope for stream and query_params. Forms need no second read.
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !matches!(classify_media_type(content_type), MediaTypeKind::Json) {
        *request.body_mut() = Body::empty();
    }
    let media = if form.is_some() {
        "multipart/form-data"
    } else {
        "application/json"
    };
    if let Some(input) = request.extensions_mut().get_mut::<RequestBodyInput>() {
        input.body.clear();
        input.cached_body = Some(ParsedBody::from_client_body(body.clone()));
        input.form_fields = None;
        input
            .headers
            .insert(CONTENT_TYPE.as_str().to_owned(), media.to_owned());
        input.headers.remove(CONTENT_LENGTH.as_str());
    }
    request.headers_mut().remove(CONTENT_LENGTH);
    request
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(media));
    request.extensions_mut().insert(Authorized {
        parsed: body.clone(),
        form,
    });
    Ok(())
}

// The last scalar selected the authorized index. Do not let an earlier name override it at the provider.
fn authorized_parts(form: FormParts, body: &JsonObject) -> Result<FormParts, RewriteError> {
    let name = body
        .get(COLLECTION)
        .and_then(JsonValue::as_str)
        .ok_or(RewriteError::MissingCollection)?;
    let selected = form
        .items
        .iter()
        .rposition(|part| part.name == COLLECTION)
        .ok_or(RewriteError::MissingCollection)?;
    let mut items = Vec::with_capacity(form.items.len());
    for (index, mut part) in form.items.into_iter().enumerate() {
        part.value = if index == selected {
            PartValue::Text(name.to_owned())
        } else if matches!(part.name.as_str(), COLLECTION | "collectionName[]") {
            continue;
        } else {
            part.value
        };
        items.push(part);
    }
    Ok(FormParts { items })
}
