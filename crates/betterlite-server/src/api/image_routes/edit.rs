use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Extension, Request};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::{FormParts, PartValue, UploadFile};
use betterlite_core::operation::Operation;
use betterlite_core::operation::image_edit::ImageEditRequest as DispatchEditRequest;
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_core::routes::CallType;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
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

use super::edit_outbound::EditCall;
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
    finish(state, data, &uploads, incoming).await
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

async fn finish(
    state: &ImageState,
    data: JsonMap,
    files: &Uploads,
    incoming: Incoming,
) -> Response {
    let deployment = match deployment_or_failure(state, &data, &incoming.call_id).await {
        Ok(deployment) => deployment,
        Err(response) => return *response,
    };
    let calls = Arc::new(EditCall {
        calls: Arc::clone(&state.calls),
        headers: Mutex::new(AdditionalHeaders::new()),
    });
    let operation = Operation::ImageEdit(DispatchEditRequest {
        call_id: incoming.call_id.clone(),
        model_id: deployment.model_id.clone(),
        prompt: data
            .get("prompt")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        image: (!files.image.is_empty()).then_some(files.image.clone()),
        mask: (!files.mask.is_empty()).then_some(files.mask.clone()),
        options: optional_fields(&data),
        dispatch: Arc::clone(&state.dispatch),
        calls: Arc::<EditCall>::clone(&calls),
    });
    let answer = Answer {
        incoming: &incoming,
        deployment,
        data,
        call_id: incoming.call_id.as_str(),
        entry: "image_edit",
    };
    let dispatched = answer.dispatch(&state.dispatch, operation).await;
    // Compatible providers can put arbitrary fields in the body. Only the edit port supplies trusted headers.
    let (headers, price) = edit_headers(&calls, deployment);
    let result = dispatched.map(|(body, _metadata)| (body, price));
    respond(state, &answer, result, &headers, CallType::AimageEdit).await
}

fn edit_headers(
    calls: &EditCall,
    deployment: &ChatDeployment,
) -> (AdditionalHeaders, Option<JsonValue>) {
    let mut headers = mem::take(&mut *calls.headers.lock().unwrap_or_else(PoisonError::into_inner));
    // Edits forward the original provider header too, even when the gateway normalizes its price.
    let price = headers
        .get(RESPONSE_COST_HEADER)
        .cloned()
        .and_then(reported_cost);
    // The image route dispatches once to the selected deployment.
    let router = [
        ("x-litellm-model-name", deployment.litellm_model.as_str()),
        ("x-litellm-model-group", deployment.model_group.as_str()),
        ("x-litellm-attempted-retries", "0"),
        ("x-litellm-attempted-fallbacks", "0"),
    ];
    headers.extend(
        router
            .into_iter()
            .map(|(name, value)| (name.to_owned(), Json::Text(value.to_owned()))),
    );
    (headers, price)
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
    if !data.contains_key("prompt") {
        data.insert(String::from("prompt"), JsonValue::Null);
    }
    data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(call_id.to_owned()),
    );
    data
}
