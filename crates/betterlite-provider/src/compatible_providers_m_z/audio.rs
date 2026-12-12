use super::identity::explicit_base;
use super::support::sensitive;
use crate::api::transcription_http::reply::TranscriptionReply;
use crate::operation::{OperationError, success};
use crate::prepared::deployment::Deployment;
use betterlite_context::media_config_selection::audio_transcription::AudioTranscriptionConfigTag as Tag;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::call_helpers::headers::{AdditionalHeaders, set_provider_response_headers};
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
use std::slice;
use url::Url;
use uuid::Uuid;

pub struct AudioCall {
    pub file: ProcessedAudioFile,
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

pub async fn transcribe<Transport: TranscriptionTransport>(
    tag: Tag,
    deployment: &Deployment,
    call: &AudioCall,
    transport: &Transport,
) -> Result<(TranscriptionReply, Object), AudioError> {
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
    call: &AudioCall,
) -> Result<(String, Headers, Vec<MultipartPart>), AudioError> {
    let key = deployment.api_key.as_ref();
    let runtime = deployment.regional.as_deref();
    let env = |name: &str| runtime?.compatible_m_z.environment.get(name);
    let base = explicit_base(deployment);
    let empty = Headers::new();
    let (url, auth, fields, file) = if tag == Tag::OVHCloud {
        let auth = ovh::validate_environment(&empty, key, env("OVHCLOUD_API_KEY"));
        let body = ovh::transcription_request(&deployment.model, &call.file, &call.params);
        (ovh::complete_url(base), auth, body.fields, body.file)
    } else if tag == Tag::Scaleway {
        let auth = scaleway::validate_environment(&empty, key, env("SCW_SECRET_KEY"))?;
        let body = scaleway::transcription_request(&deployment.model, &call.file, &call.params);
        (scaleway::complete_url(base), auth, body.fields, body.file)
    } else {
        return Err(AudioError::Unsupported);
    };
    let mut parts = Vec::new();
    for (name, value) in fields {
        let values = value
            .as_array()
            .map_or(slice::from_ref(&value), Vec::as_slice);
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
