use super::super::transport::{EditUsage, RecordingClient, Reply};
use std::sync::{Mutex, PoisonError};

use betterlite_core::api::image_edit_call::call::ImageEditStep;
use betterlite_core::api::image_edit_call::error::{
    ImageEditError, ImageEditException, ProviderFailure,
};
use betterlite_core::api::image_edit_call::send::{ImageEditProvider, ImageEditSendRequest};
use betterlite_core::api::image_input_options::options::ImageEditOptionalRequestParams;
use betterlite_core::api::image_input_options::selection::{
    OptionalParamsPolicy, optional_params_image_edit,
};
use betterlite_core::operation::image_edit::ImageEditResult;
use betterlite_core::operation::image_generation::{ImageGenerationResult, ImageRouteFailure};
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::{
    ImageFile, ImageFiles, ImageParams, ImageResponse,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::credentials::OpenAiCredentials;
use betterlite_openai::image_edits::environment::{complete_url, validate_environment};
use betterlite_openai::image_edits::family::{
    ImageEditFamily, SUPPORTED_OPENAI_PARAMS, select_image_edit_family,
};
use betterlite_openai::image_edits::file::{ImageEditFile, multipart_parts};
use betterlite_openai::image_edits::request::{
    ImageEditForm, ImageEditRequest as SdkEditRequest, transform_image_edit_request,
};
use betterlite_openai::image_edits::response::transform_image_edit_response;
use betterlite_openai::openai_base_config::Headers;
use betterlite_redact::secret::Redactor;
use http::Method;
use indexmap::IndexMap;
use uuid::Uuid;

use super::super::error;
use super::super::operations::answer::generated;
use super::super::success::now_seconds;
use super::OpenAiOptions;
use crate::api::responses_read_routes::processor::ServerProcessor;

// the OpenAI SDK's edit for the picked deployment: its multipart request at the deployment's base, key and organization
pub(super) struct OpenAiEdits<'call> {
    pub(super) client: &'call RecordingClient,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) kept: &'call Mutex<Option<ImageEditResult>>,
    pub(super) redactor: &'call Redactor,
}

impl ImageEditProvider for OpenAiEdits<'_> {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_OPENAI_PARAMS.map(str::to_owned).to_vec()
    }

    fn use_multipart_form_data(&self) -> bool {
        true
    }

    fn map_edit_options(
        &self,
        options: &ImageEditOptionalRequestParams,
        model: &str,
        policy: &OptionalParamsPolicy,
    ) -> Result<ImageParams, ImageEditError> {
        optional_params_image_edit(&OpenAiOptions, model, options, policy)
    }

    // the request is built before the send, so the pending edit borrows only the route
    fn send(&self, request: ImageEditSendRequest<'_>) -> Result<ImageEditStep<'_>, ImageEditError> {
        let (outbound, data) = edit_request(self.deployment, &request)?;
        if let Some(handle) = &self.client.logging {
            let mut held = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            let record = pre_call_record(request.prompt, &outbound, data);
            pre_call(&mut held, &record, &ServerProcessor::env(self.redactor)).map(drop)?;
        }
        Ok(ImageEditStep::Pending(Box::pin(self.sent(outbound))))
    }
}

// async_image_edit_handler's pre_call before the POST: the prompt, the form's fields, the complete URL and the headers
fn pre_call_record(prompt: Option<&str>, outbound: &OutboundRequest, data: ImageParams) -> PreCall {
    let headers = outbound
        .headers
        .iter()
        .map(|(name, value)| {
            let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
            (name.as_str().to_owned(), Json::Text(text))
        })
        .collect();
    PreCall {
        input: prompt.map_or(Json::Null, |text| Json::Text(text.to_owned())),
        model: None,
        additional_args: AdditionalArgs {
            api_base: Some(outbound.url.to_string()),
            headers: Some(headers),
            complete_input_dict: Some(RawBody::Object(data)),
            request_str: None,
            openai_sdk: None,
            passthrough: IndexMap::new(),
        },
    }
}

impl OpenAiEdits<'_> {
    async fn sent(&self, outbound: OutboundRequest) -> Result<ImageResponse, ImageEditError> {
        let client = &self.client.inner;
        let stream = client
            .send_following(outbound)
            .await
            .map_err(|source| upstream(500, source.to_string()))?;
        let response = stream
            .buffered(client.limits.body_bytes)
            .await
            .map_err(|source| upstream(500, source.to_string()))?;
        self.client.received(&response, Reply::Http);
        if !(200..=299).contains(&response.status) {
            return Err(upstream(
                response.status,
                decode_replacing_invalid(&response.body),
            ));
        }
        kept_reply(response.status, &response.body, self.kept)
    }
}

// HTTPX edits keep the supplied image usage. Only the generation SDK adds chat aliases.
pub(super) fn kept_reply(
    status: u16,
    body: &[u8],
    kept: &Mutex<Option<ImageEditResult>>,
) -> Result<ImageResponse, ImageEditError> {
    let reply = transform_image_edit_response(status, body, now_seconds())
        .map_err(|source| upstream(source.status().unwrap_or(500), error::edit_message(&source)))?;
    let mut answered = serde_json::to_value(&reply).and_then(serde_json::from_value)?;
    if let Json::Object(fields) = &mut answered {
        let original = serde_json::from_slice::<EditUsage>(body)?;
        if let Some(usage) = original.usage {
            fields.insert("usage".to_owned(), Json::Object(usage));
        }
    }
    *kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(ImageEditResult {
        reply,
        body: answered,
    });
    Ok(ImageResponse::default())
}

// OpenAI's form from every upload B999 handed the send, taken once by the handler's request transform, since the handler carries one image
pub(super) struct HeldForm(pub(super) Mutex<Option<ImageEditForm>>);

impl HeldForm {
    pub(super) fn take(&self) -> Result<(ImageParams, ImageFiles), ImageEditError> {
        let taken = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        let form = taken.ok_or_else(|| {
            ImageEditError::Raised(String::from(
                "the image edit form was already handed to the request",
            ))
        })?;
        Ok((form.data, form.files))
    }
}

// OpenAIImageEditConfig.transform_image_edit_request over the uploads B999 handed the send
pub(super) fn sdk_form(
    family: ImageEditFamily,
    request: &ImageEditSendRequest<'_>,
) -> Result<ImageEditForm, ImageEditError> {
    let edit = SdkEditRequest {
        model: request.model.to_owned(),
        prompt: request.prompt.map(str::to_owned),
        image: Some(request.images.iter().map(nameless).map(Some).collect()),
        mask: request.mask.map(|mask| vec![Some(nameless(mask))]),
        options: request.optional_params.clone(),
    };
    transform_image_edit_request(family, &edit)
        .map_err(|source| upstream(source.status().unwrap_or(500), error::edit_message(&source)))
}

fn edit_request(
    deployment: &ChatDeployment,
    request: &ImageEditSendRequest<'_>,
) -> Result<(OutboundRequest, ImageParams), ImageEditError> {
    let form = sdk_form(select_image_edit_family(request.model), request)?;
    let url = complete_url(&deployment.api_base)
        .map_err(|source| upstream(source.status().unwrap_or(500), error::edit_message(&source)))?;
    let credentials = OpenAiCredentials {
        api_base: deployment.api_base.clone(),
        api_key: deployment.api_key.clone(),
        organization: deployment.organization.clone(),
    };
    let mut headers = validate_environment(&Headers::default(), &credentials)
        .map_err(|source| upstream(source.status().unwrap_or(500), error::edit_message(&source)))?;
    if let Some(extra) = request.extra_headers {
        headers.extend(header_map(extra).map_err(|source| upstream(500, source.to_string()))?);
    }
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
    Ok((outbound, form.data))
}

// the proxy hands BytesIO uploads, not BufferedReaders, so the transform names them image.png and mask.png
fn nameless(file: &ImageFile) -> ImageEditFile {
    ImageEditFile {
        content: file.content.clone(),
        name: None,
    }
}

// what the SDK raised, with the status it carried; image_edit's exception_type classifies it by that status
pub(super) const fn upstream(status_code: u16, message: String) -> ImageEditError {
    ImageEditError::Provider(ProviderFailure {
        status_code,
        message,
        status_code_is_synthesized: false,
    })
}

// a list repeats its field, and a nested value has no form spelling
fn push_field(
    parts: &mut Vec<MultipartPart>,
    name: &str,
    value: &Json,
) -> Result<(), ImageEditError> {
    if let Json::List(items) = value {
        for item in items {
            push_field(parts, name, item)?;
        }
        return Ok(());
    }
    let Some(text) = field_text(value) else {
        return Err(upstream(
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

// OpenAI preserves the raw SDK reply. Other providers return the transformed ImageResponse.
pub(super) fn finish(
    answer: Result<ImageResponse, ImageEditException>,
    sdk: Option<ImageEditResult>,
    client: &RecordingClient,
) -> Result<ImageEditResult, ImageRouteFailure> {
    match (answer, sdk) {
        (Ok(_response), Some(result)) => Ok(result),
        (Ok(response), None) => {
            let ImageGenerationResult { reply, body } = generated(response)?;
            Ok(ImageEditResult { reply, body })
        }
        (Err(exception), _sdk) => Err(client.mapped(exception.class, exception.message)),
    }
}

mod tests;
