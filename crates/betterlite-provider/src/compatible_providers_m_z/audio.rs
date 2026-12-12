use super::identity::explicit_base;
use super::support::sensitive;
use crate::api::transcription_http::reply::TranscriptionReply;
use crate::operation::{OperationError, success};
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use betterlite_context::media_config_selection::audio_transcription::{
    AudioTranscriptionConfigTag as Tag, select_transcription_config,
};
use betterlite_core::api::transcription_call::dispatch::{
    TranscriptionAnswer, TranscriptionProviderReply,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::ovhcloud_audio::{reply as ovh_reply, request as ovh};
use betterlite_openai::ovhcloud_chat::error::OvhCloudError;
use betterlite_openai::scaleway_audio::{
    error::ScalewayAudioError, reply as scaleway_reply, request as scaleway,
};
use betterlite_openai::transcription::transport::TranscriptionTransport;
use http::Method;
use std::collections::BTreeMap;
use std::slice;
use url::Url;
use uuid::Uuid;

pub struct AudioCall<'call> {
    pub file: &'call ProcessedAudioFile,
    pub params: Object,
    pub boundary: Uuid,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("the audio provider is not OVHCloud or Scaleway")]
    Unsupported,
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Ovhcloud(#[from] OvhCloudError),
    #[error(transparent)]
    Scaleway(#[from] ScalewayAudioError),
    #[error("invalid transcription URL")]
    Url(#[from] url::ParseError),
}

pub async fn transcribe<Transport>(
    tag: Tag,
    deployment: &Deployment,
    call: &AudioCall<'_>,
    transport: &Transport,
) -> Result<(TranscriptionReply, Object), AudioError>
where
    Transport: TranscriptionTransport,
{
    let (url, auth, parts) = form(tag, deployment, call)?;
    let request = OutboundRequest {
        method: Method::POST,
        url: Url::parse(&url)?,
        query: Vec::new(),
        headers: sensitive(&auth)?,
        body: RequestBody::Multipart {
            boundary: call.boundary.simple().to_string(),
            parts,
        },
        deadline: deployment.timeout,
    };

    let sent = transport
        .send(request)
        .await
        .map_err(|source| OperationError::Http { source })?;
    let answer = success(sent)?;
    let flat = flatten_headers(&answer.headers);
    let provider_headers = set_provider_response_headers(&AdditionalHeaders::new(), &flat);
    let headers = flat.into_iter().collect();
    let (response, hidden) = if tag == Tag::OVHCloud {
        let reply = ovh_reply::decode_transcription_reply(&answer.body, answer.status, &headers)?;
        (reply.response, reply.hidden)
    } else {
        let reply =
            scaleway_reply::decode_transcription_reply(&answer.body, answer.status, &headers)?;
        (reply.response, reply.hidden)
    };
    Ok((
        TranscriptionReply {
            response,
            provider_headers,
        },
        hidden,
    ))
}

fn form(
    tag: Tag,
    deployment: &Deployment,
    call: &AudioCall<'_>,
) -> Result<(String, Headers, Vec<MultipartPart>), AudioError> {
    let key = deployment.api_key.as_ref();
    let runtime = deployment.regional.as_deref();
    let env = |name: &str| runtime?.compatible_m_z.environment.get(name);
    let base = explicit_base(deployment);
    let empty = Headers::new();
    let (url, auth, fields, file) = if tag == Tag::OVHCloud {
        let auth = ovh::validate_environment(&empty, key, env("OVHCLOUD_API_KEY"));
        let body = ovh::transcription_request(&deployment.model, call.file, &call.params);
        (ovh::complete_url(base), auth, body.fields, body.file)
    } else if tag == Tag::Scaleway {
        let auth = scaleway::validate_environment(&empty, key, env("SCW_SECRET_KEY"))?;
        let body = scaleway::transcription_request(&deployment.model, call.file, &call.params);
        (scaleway::complete_url(base), auth, body.fields, body.file)
    } else {
        return Err(AudioError::Unsupported);
    };
    let mut parts = Vec::new();
    for (name, value) in fields {
        let values = value
            .as_array()
            .map_or_else(|| slice::from_ref(&value), Vec::as_slice);
        for item in values {
            let data = item
                .as_str()
                .map_or_else(|| item.to_string(), str::to_owned);
            parts.push(MultipartPart {
                name: name.clone(),
                file_name: None,
                content_type: None,
                data: data.into_bytes(),
            });
        }
    }
    parts.push(MultipartPart {
        name: String::from("file"),
        file_name: Some(file.filename),
        content_type: Some(file.content_type),
        data: file.file_content,
    });
    Ok((url, auth, parts))
}

#[must_use]
pub fn select(model: &str, catalog: &ModelCatalog) -> Option<Tag> {
    let (slug, bare) = model.split_once('/')?;
    let provider = slug.parse::<ProviderId>().ok()?;
    if !matches!(provider, ProviderId::Ovhcloud | ProviderId::Scaleway) {
        return None;
    }
    select_transcription_config(bare, provider, catalog, catalog)
}

pub async fn dispatch<Transport>(
    tag: Tag,
    deployment: &Deployment,
    data: &JsonObject,
    file: &ProcessedAudioFile,
    transport: &Transport,
) -> Result<TranscriptionAnswer, Box<ProxyException>>
where
    Transport: TranscriptionTransport,
{
    let call = AudioCall {
        file,
        params: convert(data).map_err(|error| exception(&AudioError::Operation(error)))?,
        boundary: Uuid::new_v4(),
    };
    let (reply, _hidden) = transcribe(tag, deployment, &call, transport)
        .await
        .map_err(|error| exception(&error))?;
    Ok(TranscriptionAnswer::Reply(Box::new(
        TranscriptionProviderReply {
            response: reply.response,
            provider_headers: reply.provider_headers,
        },
    )))
}

fn exception(error: &AudioError) -> Box<ProxyException> {
    let provider_status = match error {
        AudioError::Operation(OperationError::Provider { response }) => Some(response.status),
        AudioError::Scaleway(source) => Some(source.status_code),
        AudioError::Ovhcloud(source) => source.status_code,
        AudioError::Operation(_) | AudioError::Url(_) | AudioError::Unsupported => None,
    };
    // A decode failure can carry a successful HTTP status. Like a transport failure,
    // it becomes an APIConnectionError whose empty type renders as null.
    let (status, error_type) = match provider_status {
        Some(429) => (429, "throttling_error"),
        Some(500) => (500, "internal_server_error"),
        Some(status @ 400..) => (status, ""),
        Some(_) | None => (500, ""),
    };
    Box::new(ProxyException::new(ProxyExceptionInit {
        message: error.to_string(),
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}
