use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Extension, Request};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::operation::Operation;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditRequest as DispatchEditRequest, ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::OpenAiCredentials;
use betterlite_openai::image_edits::environment::{complete_url, validate_environment};
use betterlite_openai::image_edits::family::select_image_edit_family;
use betterlite_openai::image_edits::file::{ImageEditFile, multipart_parts};
use betterlite_openai::image_edits::request::{
    ImageEditRequest as SdkEditRequest, transform_image_edit_request,
};
use betterlite_openai::image_edits::response::transform_image_edit_response;
use betterlite_openai::image_generation::decode::original_response;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::Method;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::auth::auth_identity::AuthContext;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;
use crate::request_form::decode_request_form;
use crate::routing::simple_shuffle::pick_deployment;

use super::edit_form::{edit_data, parse_form, prompt_of, upload_list};
use super::incoming::{self, Incoming};
use super::success::{Answer, execute, failure_response, now_seconds, optional_fields};
use super::{ImageCalls, ImageState, error, provider_model};

pub(super) async fn handle(
    state: &ImageState,
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    path_model: Option<String>,
) -> Response {
    let incoming = match incoming::read(caller, tasks, request, state.limits.max_json_bytes).await {
        Ok(incoming) => incoming,
        Err(response) => return response,
    };
    let Incoming {
        parts,
        bytes,
        call_id,
        auth,
        tasks: tracker,
    } = incoming;
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let form = match decode_request_form(&bytes, content_type.as_bytes(), &state.limits) {
        Ok(form) => form,
        Err(source) => {
            let message = source.to_string();
            let failure = ImageRouteFailure::plain(400, Some("invalid_request_error"), &message);
            return failure_response(state, JsonMap::new(), &failure, &call_id).await;
        }
    };
    // FastAPI validates and the handler rejects the declared upload fields before any common processing
    let uploads = match parse_form(&form) {
        Ok(uploads) => uploads,
        Err(response) => return *response,
    };
    let input = PreCallInput {
        data: edit_data(&uploads, &call_id),
        request: &parts,
        key: &auth,
        route_type: RouteType::ImageEdit,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: path_model.as_deref(),
        skip_guardrails: false,
    };
    let output = match state.pre_call_edit.pre_call(input).await {
        Ok(output) => output,
        Err(source) => {
            let failure = error::pre_call_failure(&source);
            return failure_response(state, source.data, &failure, &call_id).await;
        }
    };
    let data = output.data;
    let body_model = data.get("model").and_then(JsonValue::as_str);
    let Some(model) = body_model.map(str::to_owned) else {
        let failure = error::missing_model();
        return failure_response(state, data, &failure, &call_id).await;
    };
    let Ok(deployment) = pick_deployment(&state.calls.executor, &model) else {
        let failure = error::unknown_model(&model);
        return failure_response(state, data, &failure, &call_id).await;
    };
    let calls: Arc<dyn EditPort> = Arc::clone(&state.calls);
    let operation = Operation::ImageEdit(DispatchEditRequest {
        call_id: call_id.clone(),
        model_id: deployment.model_id.clone(),
        prompt: prompt_of(&data),
        image: upload_list(&uploads.image),
        mask: upload_list(&uploads.mask),
        options: optional_fields(&data),
        dispatch: Arc::clone(&state.dispatch),
        calls,
    });
    execute(
        state,
        operation,
        Answer {
            auth: &auth,
            deployment,
            data,
            call_id: &call_id,
            tasks: &tracker,
            entry: "image_edit",
        },
    )
    .await
}

#[async_trait]
impl EditPort for ImageCalls {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        image: Option<&[ImageEditFile]>,
        mask: Option<&[ImageEditFile]>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        // litellm.aimage_edit takes image as a required argument, so a form without one fails here
        let Some(files) = image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let provider_model = provider_model(&deployment);
        let family = select_image_edit_family(&provider_model);
        let request = SdkEditRequest {
            model: provider_model,
            prompt: prompt.map(str::to_owned),
            image: Some(files.iter().cloned().map(Some).collect()),
            mask: mask.map(|files| files.iter().cloned().map(Some).collect()),
            options: options.clone(),
        };
        let form = transform_image_edit_request(family, &request)
            .map_err(|source| error::edit_failure(&source))?;
        let url =
            complete_url(&deployment.api_base).map_err(|source| error::edit_failure(&source))?;
        let credentials = OpenAiCredentials {
            api_base: deployment.api_base.clone(),
            api_key: deployment.api_key.clone(),
            organization: deployment.organization.clone(),
        };
        let headers = validate_environment(&Headers::default(), &credentials)
            .map_err(|source| error::edit_failure(&source))?;
        let mut parts = Vec::new();
        for (name, value) in &form.data {
            push_field(&mut parts, name, value)?;
        }
        parts.extend(multipart_parts(&form.files));
        let outbound = OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers,
            body: RequestBody::Multipart {
                boundary: Uuid::new_v4().to_string(),
                parts,
            },
            deadline: deployment.timeout,
        };
        let stream = self
            .executor
            .client
            .send_following(outbound)
            .await
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        let response = stream
            .buffered(self.executor.client.limits.body_bytes)
            .await
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        if !(200..=299).contains(&response.status) {
            return Err(error::provider_failure(
                response.status,
                decode_replacing_invalid(&response.body),
            ));
        }
        let reply = transform_image_edit_response(response.status, &response.body, now_seconds())
            .map_err(|source| error::edit_failure(&source))?;
        let body = original_response(&response.body)
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        Ok(ImageEditResult { reply, body })
    }
}

// a list repeats its field, and a nested value has no form spelling
fn push_field(
    parts: &mut Vec<MultipartPart>,
    name: &str,
    value: &Json,
) -> Result<(), ImageRouteFailure> {
    match value {
        Json::List(items) => {
            for item in items {
                push_field(parts, name, item)?;
            }
            Ok(())
        }
        Json::Null => text_part(parts, name, String::new()),
        Json::Bool(flag) => text_part(parts, name, flag.to_string()),
        Json::Number(number) => text_part(parts, name, number.to_string()),
        Json::Text(text) => text_part(parts, name, text.clone()),
        Json::Object(_fields) => Err(error::provider_failure(
            500,
            String::from("a nested image edit field has no multipart spelling"),
        )),
    }
}

fn text_part(
    parts: &mut Vec<MultipartPart>,
    name: &str,
    text: String,
) -> Result<(), ImageRouteFailure> {
    parts.push(field_part(name, text));
    Ok(())
}

fn field_part(name: &str, text: String) -> MultipartPart {
    MultipartPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        data: text.into_bytes(),
    }
}
