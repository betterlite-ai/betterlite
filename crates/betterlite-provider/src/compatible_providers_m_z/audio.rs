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
use betterlite_http::proxy::UpstreamResponse;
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
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use http::Method;
use secrecy::SecretString;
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
    #[error("reading the {name} variable failed")]
    Secret {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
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
    let variable = variable_key(tag, deployment).await?;
    let (url, auth, body) = form(tag, deployment, call, variable.as_ref())?;
    let request = OutboundRequest {
        method: Method::POST,
        url: Url::parse(&url)?,
        query: Vec::new(),
        headers: sensitive(&auth)?,
        body,
        deadline: deployment.timeout,
    };

    let sent = transport
        .send(request)
        .await
        .map_err(|source| OperationError::Http { source })?;
    decode(tag, &success(sent)?)
}

fn decode(tag: Tag, answer: &UpstreamResponse) -> Result<(TranscriptionReply, Object), AudioError> {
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

// the OVHCloud and Scaleway configs read their variable through get_secret_str only when the call passed no key, so an empty one asks nothing
async fn variable_key(
    tag: Tag,
    deployment: &Deployment,
) -> Result<Option<SecretString>, AudioError> {
    let name = if tag == Tag::OVHCloud {
        "OVHCLOUD_API_KEY"
    } else if tag == Tag::Scaleway {
        "SCW_SECRET_KEY"
    } else {
        return Ok(None);
    };
    let Some(runtime) = deployment.regional.as_deref() else {
        return Ok(None);
    };
    if deployment.api_key.is_some() {
        return Ok(None);
    }
    runtime
        .secrets
        .secret_str(name)
        .await
        .map_err(|source| AudioError::Secret { name, source })
}

fn form(
    tag: Tag,
    deployment: &Deployment,
    call: &AudioCall<'_>,
    variable: Option<&SecretString>,
) -> Result<(String, Headers, RequestBody), AudioError> {
    let key = deployment.api_key.as_ref();
    let base = explicit_base(deployment);
    let empty = Headers::new();
    let (url, auth, fields, file) = if tag == Tag::OVHCloud {
        let auth = ovh::validate_environment(&empty, key, variable);
        let body = ovh::transcription_request(&deployment.model, call.file, &call.params);
        (ovh::complete_url(base), auth, body.fields, body.file)
    } else if tag == Tag::Scaleway {
        let auth = scaleway::validate_environment(&empty, key, variable)?;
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
    Ok((url, auth, multipart(call.boundary, parts, file)))
}

fn multipart(
    boundary: Uuid,
    mut parts: Vec<MultipartPart>,
    file: ProcessedAudioFile,
) -> RequestBody {
    parts.push(MultipartPart {
        name: String::from("file"),
        file_name: Some(file.filename),
        content_type: Some(file.content_type),
        data: file.file_content,
    });
    RequestBody::Multipart {
        boundary: boundary.simple().to_string(),
        parts,
    }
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

pub(super) fn exception(error: &AudioError) -> Box<ProxyException> {
    let provider_status = match error {
        AudioError::Operation(OperationError::Provider { response }) => Some(response.status),
        AudioError::Scaleway(source) => Some(source.status_code),
        AudioError::Ovhcloud(source) => source.status_code,
        AudioError::Operation(_)
        | AudioError::Url(_)
        | AudioError::Unsupported
        | AudioError::Secret { .. } => None,
    };

    // Decode failures below 400 map to APIConnectionError, whose empty type renders as null.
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
