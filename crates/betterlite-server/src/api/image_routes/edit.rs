use std::sync::Arc;

use axum::extract::{Extension, Request};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_core::operation::Operation;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditRequest as DispatchEditRequest,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;
use crate::request_form::decode_request_form;
use crate::routing::simple_shuffle::pick_deployment;

use super::edit_form::{Uploads, edit_data, parse_form, prompt_of, upload_list};
use super::incoming::{self, Incoming};
use super::success::{Answer, execute, failure_response, optional_fields};
use super::{Caller, ImageState, error};

pub(super) async fn handle(
    state: &ImageState,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    path_model: Option<String>,
) -> Response {
    let incoming = match incoming::read(caller, tasks, request, state.limits.max_json_bytes).await {
        Ok(incoming) => incoming,
        Err(response) => return *response,
    };
    let Incoming {
        parts,
        bytes,
        call_id,
        auth,
        tasks: tracker,
    } = incoming;
    let call = Caller {
        parts: &parts,
        auth: &auth,
        call_id: &call_id,
        tasks: &tracker,
    };
    let form = match decode_form(state, &bytes, &call).await {
        Ok(form) => form,
        Err(response) => return *response,
    };
    // FastAPI validates and the handler rejects the declared upload fields before any common processing
    let uploads = match parse_form(&form) {
        Ok(uploads) => uploads,
        Err(response) => return *response,
    };
    let data = match run_pre_call(state, &uploads, path_model.as_deref(), &call).await {
        Ok(data) => data,
        Err(response) => return *response,
    };
    finish(state, data, &uploads, call).await
}

async fn decode_form(
    state: &ImageState,
    bytes: &[u8],
    call: &Caller<'_>,
) -> Result<FormParts, Box<Response>> {
    let content_type = call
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
            let response = failure_response(state, &JsonMap::new(), &failure, call.call_id);
            Err(Box::new(response.await))
        }
    }
}

async fn run_pre_call(
    state: &ImageState,
    uploads: &Uploads,
    path_model: Option<&str>,
    call: &Caller<'_>,
) -> Result<JsonMap, Box<Response>> {
    let input = PreCallInput {
        data: edit_data(uploads, call.call_id),
        request: call.parts,
        key: call.auth,
        route_type: RouteType::ImageEdit,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: path_model,
        skip_guardrails: false,
    };
    match state.pre_call_edit.pre_call(input).await {
        Ok(output) => Ok(output.data),
        Err(source) => {
            let failure = error::pre_call_failure(&source);
            let response = failure_response(state, &source.data, &failure, call.call_id);
            Err(Box::new(response.await))
        }
    }
}

async fn finish(
    state: &ImageState,
    data: JsonMap,
    uploads: &Uploads,
    call: Caller<'_>,
) -> Response {
    let Some(model) = data
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
    else {
        let failure = error::missing_model();
        return failure_response(state, &data, &failure, call.call_id).await;
    };
    let Ok(deployment) = pick_deployment(&state.calls.executor, &model) else {
        let failure = error::unknown_model(&model);
        return failure_response(state, &data, &failure, call.call_id).await;
    };
    let calls: Arc<dyn EditPort> = Arc::clone(&state.calls);
    let operation = Operation::ImageEdit(DispatchEditRequest {
        call_id: call.call_id.to_owned(),
        model_id: deployment.model_id.clone(),
        prompt: prompt_of(&data),
        image: upload_list(&uploads.image),
        mask: upload_list(&uploads.mask),
        options: optional_fields(&data),
        dispatch: Arc::clone(&state.dispatch),
        calls,
    });
    let answer = Answer {
        auth: call.auth,
        deployment,
        data,
        call_id: call.call_id,
        tasks: call.tasks,
        entry: "image_edit",
    };
    execute(state, operation, &answer).await
}
