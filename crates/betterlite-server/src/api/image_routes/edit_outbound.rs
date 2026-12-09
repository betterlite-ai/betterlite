use async_trait::async_trait;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditResult,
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
use http::Method;
use uuid::Uuid;

use super::success::now_seconds;
use super::{ImageCalls, error, provider_model};

#[async_trait]
impl EditPort for ImageCalls {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        // litellm.aimage_edit takes image as a required argument, so a form without one fails here
        let Some(image) = files.image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let request = EditCall {
            deployment: &deployment,
            prompt,
            files: image,
            mask: files.mask,
            options,
        };
        let outbound = edit_request(request)?;
        self.send_edit(outbound).await
    }
}

// the deployment and the form values one edit call forwards; every field is a borrow, so the bundle copies freely
#[derive(Clone, Copy)]
struct EditCall<'call> {
    deployment: &'call ChatDeployment,
    prompt: Option<&'call str>,
    files: &'call [ImageEditFile],
    mask: Option<&'call [ImageEditFile]>,
    options: &'call ImageParams,
}

fn edit_request(call: EditCall<'_>) -> Result<OutboundRequest, ImageRouteFailure> {
    let model = provider_model(call.deployment);
    let family = select_image_edit_family(&model);
    let request = SdkEditRequest {
        model,
        prompt: call.prompt.map(str::to_owned),
        image: Some(call.files.iter().cloned().map(Some).collect()),
        mask: call
            .mask
            .map(|files| files.iter().cloned().map(Some).collect()),
        options: call.options.clone(),
    };
    let form = transform_image_edit_request(family, &request)
        .map_err(|source| error::edit_failure(&source))?;
    let url =
        complete_url(&call.deployment.api_base).map_err(|source| error::edit_failure(&source))?;
    let credentials = OpenAiCredentials {
        api_base: call.deployment.api_base.clone(),
        api_key: call.deployment.api_key.clone(),
        organization: call.deployment.organization.clone(),
    };
    let headers = validate_environment(&Headers::default(), &credentials)
        .map_err(|source| error::edit_failure(&source))?;
    let mut parts = Vec::new();
    for (name, value) in &form.data {
        push_field(&mut parts, name, value)?;
    }
    parts.extend(multipart_parts(&form.files));
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Multipart {
            boundary: Uuid::new_v4().to_string(),
            parts,
        },
        deadline: call.deployment.timeout,
    })
}

impl ImageCalls {
    async fn send_edit(
        &self,
        outbound: OutboundRequest,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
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
        Json::Null => {
            parts.push(field_part(name, String::new()));
            Ok(())
        }
        Json::Bool(flag) => {
            parts.push(field_part(name, flag.to_string()));
            Ok(())
        }
        Json::Number(number) => {
            parts.push(field_part(name, number.to_string()));
            Ok(())
        }
        Json::Text(text) => {
            parts.push(field_part(name, text.clone()));
            Ok(())
        }
        Json::Object(_fields) => Err(error::provider_failure(
            500,
            String::from("a nested image edit field has no multipart spelling"),
        )),
    }
}

fn field_part(name: &str, text: String) -> MultipartPart {
    MultipartPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        data: text.into_bytes(),
    }
}
