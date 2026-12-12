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
use betterlite_provider::studio_dispatch::MODEL_PREFIX;
use betterlite_provider::studio_dispatch::media;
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
        match deployment.litellm_model.strip_prefix(MODEL_PREFIX) {
            Some(model) => {
                let input = media::StudioImageEditInput {
                    model,
                    prompt,
                    images: image.iter().map(|file| file.content.clone()).collect(),
                    optional_params: options,
                    api_key: deployment.api_key.as_ref(),
                    api_base: (!deployment.api_base.is_empty())
                        .then(|| deployment.api_base.as_str()),
                    created: now_seconds(),
                    timeout: deployment.timeout,
                };
                let (reply, body) = media::image_answer(
                    &self.executor.client,
                    &self.executor.vertex_dispatch_settings,
                    &input,
                    input.timeout,
                )
                .await
                .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
                Ok(ImageEditResult { reply, body })
            }
            None => {
                let outbound = edit_request(&deployment, prompt, image, files.mask, options)?;
                self.send_edit(outbound).await
            }
        }
    }
}

fn edit_request(
    deployment: &ChatDeployment,
    prompt: Option<&str>,
    files: &[ImageEditFile],
    mask: Option<&[ImageEditFile]>,
    options: &ImageParams,
) -> Result<OutboundRequest, ImageRouteFailure> {
    let family = select_image_edit_family(provider_model(deployment));
    let request = SdkEditRequest {
        model: provider_model(deployment),
        prompt: prompt.map(str::to_owned),
        image: Some(files.iter().cloned().map(Some).collect()),
        mask: mask.map(|masks| masks.iter().cloned().map(Some).collect()),
        options: options.clone(),
    };
    let form = transform_image_edit_request(family, &request).map_err(|source| {
        error::provider_failure(source.status().unwrap_or(500), error::edit_message(&source))
    })?;
    let url = complete_url(&deployment.api_base).map_err(|source| {
        error::provider_failure(source.status().unwrap_or(500), error::edit_message(&source))
    })?;
    let credentials = OpenAiCredentials {
        api_base: deployment.api_base.clone(),
        api_key: deployment.api_key.clone(),
        organization: deployment.organization.clone(),
    };
    let headers = validate_environment(&Headers::default(), &credentials).map_err(|source| {
        error::provider_failure(source.status().unwrap_or(500), error::edit_message(&source))
    })?;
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
        deadline: deployment.timeout,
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
        let transformed =
            transform_image_edit_response(response.status, &response.body, now_seconds());
        let reply = transformed.map_err(|source| {
            error::provider_failure(source.status().unwrap_or(500), error::edit_message(&source))
        })?;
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
    if let Json::List(items) = value {
        for item in items {
            push_field(parts, name, item)?;
        }
        return Ok(());
    }
    let Some(text) = field_text(value) else {
        return Err(error::provider_failure(
            500,
            String::from("a nested image edit field has no multipart spelling"),
        ));
    };
    parts.push(field_part(name, text));
    Ok(())
}

fn field_text(value: &Json) -> Option<String> {
    match value {
        Json::Null => Some(String::new()),
        Json::Bool(flag) => Some(flag.to_string()),
        Json::Number(number) => Some(number.to_string()),
        Json::Text(text) => Some(text.clone()),
        Json::List(_) | Json::Object(_) => None,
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
