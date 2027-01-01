use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Extension, Request};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::{FormParts, PartValue, UploadFile};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::routes::CallType;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageFile;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::image_edits::file::ImageEditFile;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use crate::api::vector_file_routes::failure::detail_response;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::request_form::decode_request_form;

use super::edit_outbound::{EditAttempts, EditCall};
use super::success::{
    Answer, deployment_or_failure, failure_response, optional_fields, reported_cost, respond,
};
use super::{ImageState, Incoming, error, read};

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

pub(super) async fn handle(
    state: &ImageState,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    path_model: Option<String>,
) -> Response {
    let incoming = match Box::pin(read(caller, tasks, request, state.limits.max_json_bytes)).await {
        Ok(incoming) => incoming,
        Err(response) => return *response,
    };
    let form = match decode_form(state, &incoming.bytes, &incoming).await {
        Ok(form) => form,
        Err(response) => return *response,
    };
    // FastAPI validates and the handler rejects the declared upload fields before any common processing
    let uploads = match parse_form(&form) {
        Ok(uploads) => uploads,
        Err(response) => return *response,
    };
    let data = match run_pre_call(state, &uploads, path_model.as_deref(), &incoming).await {
        Ok(data) => data,
        Err(response) => return *response,
    };
    Box::pin(finish(state, data, uploads, incoming)).await
}

async fn decode_form(
    state: &ImageState,
    bytes: &[u8],
    incoming: &Incoming,
) -> Result<FormParts, Box<Response>> {
    let content_type = incoming
        .parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match decode_request_form(bytes, content_type.as_bytes(), &state.limits) {
        Ok(form) => Ok(form),
        Err(source) => {
            let message = source.to_string();
            let failure = ImageRouteFailure::plain(400, Some("invalid_request_error"), &message);
            let empty = JsonMap::new();
            let response = failure_response(state, &empty, &failure, &incoming.call_id);
            Err(Box::new(response.await))
        }
    }
}

async fn run_pre_call(
    state: &ImageState,
    uploads: &Uploads,
    path_model: Option<&str>,
    incoming: &Incoming,
) -> Result<JsonMap, Box<Response>> {
    let input = PreCallInput {
        data: edit_data(uploads, &incoming.call_id),
        request: &incoming.parts,
        key: &incoming.auth,
        route_type: RouteType::ImageEdit,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: path_model,
        skip_guardrails: false,
    };
    match state.pre_call_edit.pre_call(input).await {
        Ok(output) => Ok(output.data),
        Err(source) => {
            let failure = error::pre_call_failure(&source);
            let response = failure_response(state, &source.data, &failure, &incoming.call_id);
            Err(Box::new(response.await))
        }
    }
}

async fn finish(state: &ImageState, data: JsonMap, files: Uploads, incoming: Incoming) -> Response {
    let primary = match deployment_or_failure(state, &data, &incoming.call_id).await {
        Ok(deployment) => deployment,
        Err(response) => return *response,
    };
    let attempts = edit_attempts(state, &data, incoming, files);
    let outcome = attempts.execute(primary).await;
    let (selected, projected) = attempts
        .port
        .metadata
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .unzip();
    let deployment = selected.as_ref().unwrap_or(primary);
    let mut metadata = projected.unwrap_or_default();
    let answer = Answer {
        incoming: &attempts.incoming,
        deployment,
        data,
        call_id: &attempts.incoming.call_id,
        entry: "image_edit",
    };
    let result = outcome.map(|(body, router)| {
        let headers = &mut metadata.hidden.additional_headers;
        headers.extend(router);
        (body, edit_headers(headers, deployment))
    });
    respond(state, &answer, result, metadata, CallType::AimageEdit).await
}

fn edit_attempts(
    state: &ImageState,
    data: &JsonMap,
    incoming: Incoming,
    files: Uploads,
) -> Arc<EditAttempts> {
    let port = Arc::new(EditCall {
        calls: Arc::clone(&state.calls),
        metadata: Mutex::default(),
    });
    let mut options = optional_fields(data);
    if let Some(JsonValue::String(prompt)) = data.get("prompt") {
        options.insert(String::from("prompt"), Json::Text(prompt.clone()));
    }
    let (routed, passthrough) = options.into_iter().partition(|(key, _)| routed_field(key));
    Arc::new(EditAttempts {
        incoming,
        files,
        routed,
        passthrough,
        dispatch: Arc::clone(&state.dispatch),
        port,
    })
}

fn edit_headers(headers: &mut AdditionalHeaders, deployment: &ChatDeployment) -> Option<JsonValue> {
    for (name, value) in [
        ("x-litellm-model-name", &deployment.litellm_model),
        ("x-litellm-model-group", &deployment.model_group),
    ] {
        headers.insert(name.to_owned(), Json::Text(value.clone()));
    }
    // The original price also reaches the client under its provider header.
    headers
        .get(RESPONSE_COST_HEADER)
        .cloned()
        .and_then(reported_cost)
}

fn upload_field(name: &str) -> Option<&'static str> {
    match name {
        IMAGE_FIELD | IMAGE_ARRAY_FIELD => Some(IMAGE_FIELD),
        MASK_FIELD | MASK_ARRAY_FIELD => Some(MASK_FIELD),
        _other => None,
    }
}

// the same two spellings are the same declared field, so supplying both is refused before the form is processed
fn parse_form(parts: &FormParts) -> Result<Uploads, Box<Response>> {
    reject_duplicate_spellings(parts)?;
    let mut uploads = Uploads::default();
    for part in &parts.items {
        match (&part.name, &part.value) {
            (name, PartValue::Text(text)) => insert_text(&mut uploads, name, text)?,
            (name, PartValue::Upload(upload)) => insert_upload(&mut uploads, name, upload),
        }
    }
    Ok(uploads)
}

fn reject_duplicate_spellings(parts: &FormParts) -> Result<(), Box<Response>> {
    for (plain, bracketed) in [
        (IMAGE_FIELD, IMAGE_ARRAY_FIELD),
        (MASK_FIELD, MASK_ARRAY_FIELD),
    ] {
        if parts.items.iter().any(|part| part.name == plain)
            && parts.items.iter().any(|part| part.name == bracketed)
        {
            return Err(Box::new(detail_response(
                422,
                &format!("Cannot specify both '{plain}' and '{bracketed}'"),
            )));
        }
    }
    Ok(())
}

fn insert_text(uploads: &mut Uploads, name: &str, text: &str) -> Result<(), Box<Response>> {
    let Some(field_name) = upload_field(name) else {
        uploads.texts.insert(name.to_owned(), text.to_owned());
        return Ok(());
    };
    let detail =
        format!("'{field_name}' must be provided as a multipart file upload, not a string.");
    Err(Box::new(detail_response(422, &detail)))
}

fn insert_upload(uploads: &mut Uploads, name: &str, upload: &UploadFile) {
    let Some(field_name) = upload_field(name) else {
        return;
    };
    // uploadfile_to_bytesio keeps the upload's name, which a provider config sends as the part's filename
    let file = ImageEditFile {
        content: upload.content.clone(),
        name: Some(upload.filename.clone()),
    };
    if field_name == IMAGE_FIELD {
        uploads.image.push(file);
    } else {
        uploads.mask.push(file);
    }
}

fn edit_data(uploads: &Uploads, call_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    for (name, text) in &uploads.texts {
        let value = if name == "n" {
            text.parse::<i64>()
                .map_or_else(|_error| JsonValue::String(text.clone()), JsonValue::from)
        } else {
            JsonValue::String(text.clone())
        };
        data.insert(name.clone(), value);
    }
    // prompt exists in data for models that do not require it
    data.entry(String::from("prompt"))
        .or_insert(JsonValue::Null);
    data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(call_id.to_owned()),
    );
    data
}

// a form upload as image_edit receives it: the bytes the route read, under the name the form gave
pub(super) fn uploaded(file: &ImageEditFile) -> ImageFile {
    ImageFile {
        filename: file.name.clone(),
        content: file.content.clone(),
        content_type: None,
    }
}

pub(super) const EDIT_OPTIONS: &[&str] = &[
    "n",
    "size",
    "quality",
    "user",
    "response_format",
    "background",
    "input_fidelity",
    "imageConfig",
];

// Credentials and routing metadata must stay private.
pub(super) fn routed_field(name: &str) -> bool {
    let arguments = ["prompt", "headers", "extra_headers", "extra_body"];
    EDIT_OPTIONS.contains(&name)
        || arguments.contains(&name)
        || matches!(name, "drop_params" | "additional_drop_params")
}
