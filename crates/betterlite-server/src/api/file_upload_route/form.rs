use std::collections::BTreeMap;

use axum::Json;
use axum::body::{Body, to_bytes};
use axum::http::{StatusCode, header::CONTENT_TYPE, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_read_route::{ProviderHints, ProviderSelection, select_provider};
use betterlite_core::api::file_upload_options::{FileCreationRequest, RequestBodyRead};
use betterlite_core::api::file_upload_route::validation::{Checked, Input};
use betterlite_core::api::request_body::{JsonObject, RequestBodyInput};
use betterlite_core::api::request_form::metadata::{
    MetadataTree, MetadataValue, extract_nested_form_metadata,
};
use betterlite_core::api::request_form::values::{
    FormFields, FormParts, FormValue, PartValue, UploadFile,
};
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json as Field;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_management::scim_records::lax_bool::ScimBool;
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

use super::{Call, Failure, internal, validate_error};
use crate::api::provider_hints::{provider_from_body, provider_from_headers, provider_from_query};
use crate::api::request_intake::request::query_pairs;
use crate::auth::auth_headers::lowercased_headers;
use crate::error_handlers::request::{LocationPart, ValidationIssue};
use crate::request_body::read_request_body;
use crate::request_form::{RequestFormError, decode_request_form, last_value};

pub(super) struct Form<'form> {
    pub parts: &'form FormParts,
    pub purpose: &'form str,
    pub file: &'form UploadFile,
    pub passthrough: bool,
}

struct Cached(JsonObject);
impl RequestBodyRead for Cached {
    fn request_body(&self) -> Option<JsonObject> {
        Some(self.0.clone())
    }
}
pub(super) async fn decode(parts: &Parts, body: Body) -> Result<FormParts, Box<Response>> {
    let limits = ApiLimits::default();
    let raw = to_bytes(body, limits.max_json_bytes)
        .await
        .map_err(|_error| Box::new(too_large()))?;
    let headers = &parts.headers;
    let header = headers
        .get(CONTENT_TYPE)
        .map_or(&[][..], |value| value.as_bytes());
    match decode_request_form(&raw, header, &limits) {
        Ok(form) => Ok(form),
        Err(RequestFormError::ContentType) => Ok(FormParts::default()),
        Err(RequestFormError::BodyTooLarge) => Err(Box::new(too_large())),
        Err(error) => {
            let detail = error.to_string();
            Err(Box::new(
                (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response(),
            ))
        }
    }
}
fn too_large() -> Response {
    let error = BTreeMap::from([
        ("message", "request form body is too large"),
        ("param", "file"),
        ("type", "invalid_request_error"),
        ("code", "request_too_large"),
    ]);
    let body = Json(BTreeMap::from([("error", error)]));
    (StatusCode::PAYLOAD_TOO_LARGE, body).into_response()
}
fn issue(name: &str, kind: &str, message: &str) -> ValidationIssue {
    let loc = ["body", name]
        .map(|key| LocationPart::Field(key.to_owned()))
        .to_vec();
    ValidationIssue {
        loc,
        error_type: kind.to_owned(),
        msg: message.to_owned(),
    }
}

impl<'form> TryFrom<&'form FormParts> for Form<'form> {
    type Error = Box<Response>;
    fn try_from(parts: &'form FormParts) -> Result<Self, Self::Error> {
        let purpose_field = last_value(parts, "purpose");
        let file_field = parts.items.iter().rev().find_map(|part| match &part.value {
            PartValue::Upload(upload) if part.name == "file" => Some(upload),
            PartValue::Upload(_) | PartValue::Text(_) => None,
        });
        let mut detail = Vec::new();
        if purpose_field.is_none() {
            detail.push(issue("purpose", "missing", "Field required"));
        }
        if file_field.is_none() {
            detail.push(issue("file", "missing", "Field required"));
        }
        let text = last_value(parts, "passthrough").unwrap_or("false");
        let flag = ScimBool::deserialize(StrDeserializer::<ValueError>::new(text));
        if flag.is_err() {
            detail.push(issue(
                "passthrough",
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ));
        }
        let fields = (purpose_field, file_field, flag);
        if let (Some(purpose), Some(file), Ok(ScimBool(passthrough))) = fields {
            Ok(Self {
                parts,
                purpose,
                file,
                passthrough,
            })
        } else {
            let invalid = StatusCode::UNPROCESSABLE_ENTITY;
            Err(Box::new(
                (invalid, Json(DetailBody { detail })).into_response(),
            ))
        }
    }
}
impl<'form> Form<'form> {
    fn texts(&self) -> impl Iterator<Item = (String, String)> {
        self.parts
            .items
            .iter()
            .filter_map(|part| match &part.value {
                PartValue::Text(text) => Some((part.name.clone(), text.clone())),
                PartValue::Upload(_) => None,
            })
    }
    pub(super) fn prepare(
        &self,
        call: &Call<'_>,
        parts: &Parts,
        path: Option<&str>,
    ) -> Result<(Checked<'form>, String), Failure> {
        let sections = &call.server.config.sections;
        let input = self.input(parts);
        let parsed = read_request_body(&input, &sections.request_body, &ApiLimits::default())
            .map_err(internal)?;
        let body = Cached(parsed.body);
        let header = provider_from_headers(&parts.headers);
        let query = provider_from_query(parts.uri.query());
        let named = input.query_params.get("provider").map(String::as_str);
        let hints = ProviderHints {
            path: path.or(named),
            header: header.as_deref(),
            query: query.as_deref(),
            body: provider_from_body(&body.0),
        };
        let provider = match select_provider(hints, Some("openai")) {
            ProviderSelection::Named(name) => name,
            ProviderSelection::Missing => return Err(internal("missing provider")),
            ProviderSelection::NotText(value) => {
                return Err(internal(format!("{value} is not a valid LlmProviders")));
            }
        };
        let validation = Input {
            purpose: self.purpose,
            upload: self.file,
            storage: last_value(self.parts, "target_storage"),
            targets: last_value(self.parts, "target_model_names")
                .map(|text| Field::Text(text.to_owned())),
            request: FileCreationRequest {
                query_params: &input.query_params,
                headers: &input.headers,
                form_parts: self.parts,
                read_body: &body,
            },
        };
        let managed = sections.file_upload_options.require_managed_files;
        let checked = validation
            .validate(&sections.file_upload_validation, managed)
            .map_err(validate_error)?;
        Ok((checked, provider))
    }
    fn input(&self, parts: &Parts) -> RequestBodyInput {
        let cached_body = parts
            .extensions
            .get::<RequestBodyInput>()
            .and_then(|saved| saved.cached_body.clone());
        RequestBodyInput {
            method: parts.method.to_string(),
            route_path: parts.uri.path().to_owned(),
            headers: lowercased_headers(&parts.headers),
            query_params: query_pairs(&parts.uri).into_iter().collect(),
            body: Vec::new(),
            client_requested_model: None,
            form_fields: Some(self.texts().collect()),
            cached_body,
        }
    }
    pub(super) fn data(&self) -> Object {
        let fields: FormFields = self
            .texts()
            .map(|(name, text)| (name, FormValue::Text(text)))
            .collect();
        let (tree, warnings) = extract_nested_form_metadata(&fields, "litellm_metadata[");
        for warning in warnings {
            tracing::warn!(kind=?warning.kind,"skipped invalid upload metadata");
        }
        let mut data = Object::new();
        if !tree.is_empty() {
            data.insert("litellm_metadata".to_owned(), metadata(tree));
        }
        if self.passthrough {
            data.insert("passthrough".to_owned(), JsonValue::Bool(true));
        }
        data
    }
}

fn metadata(tree: MetadataTree) -> JsonValue {
    let fields = tree.into_iter().filter_map(|(name, value)| match value {
        MetadataValue::Object(nested) => Some((name, metadata(nested))),
        MetadataValue::Leaf(FormValue::Text(text)) => Some((name, JsonValue::String(text))),
        MetadataValue::Leaf(
            FormValue::List(_)
            | FormValue::Number(_)
            | FormValue::Upload(_)
            | FormValue::NonFinite(_)
            | FormValue::Other(_),
        ) => None,
    });
    JsonValue::Object(fields.collect())
}
