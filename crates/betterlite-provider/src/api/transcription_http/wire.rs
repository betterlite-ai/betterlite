use std::future::Future;
use std::time::Duration;

use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::selected_client::Selected;
use betterlite_models::decisions::Json;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionFileValue, AudioTranscriptionFiles,
    AudioTranscriptionRequestData,
};
use betterlite_openai::containers::container_file_http::request::read_params;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::transcription::client::SharedSession;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use url::Url;
use uuid::Uuid;

use super::config::{ClientRequest, ClientSource, Headers, TranscriptionHttpConfig};
use super::error::TranscriptionHttpError;
use super::{Prepared, TranscriptionDeps};

pub struct TranscriptionRequest {
    pub url: Url,
    pub headers: HeaderMap,
    pub body: TranscriptionBody,
    pub timeout: Option<Duration>,
}

// A raw body keeps its headers as they are; OutboundRequest would insert a content type httpx never sends
pub enum TranscriptionBody {
    Encoded(RequestBody),
    Raw(Vec<u8>),
}

pub trait TranscriptionTransport: Send + Sync {
    fn send(
        &self,
        request: TranscriptionRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send;
}

pub(super) fn select_client<'borrow, 'deps, C, S>(
    deps: &'borrow TranscriptionDeps<'deps, C, S>,
    mode: ClientKind,
    litellm_params: &Object,
    shared_session: Option<&SharedSession>,
) -> Result<Selected<'borrow, S::Client>, TranscriptionHttpError>
where
    'deps: 'borrow,
    C: TranscriptionHttpConfig,
    S: ClientSource,
{
    if let Some(supplied) = &deps.supplied
        && supplied.kind == mode
    {
        return Ok(Selected::Supplied(supplied.transport));
    }
    let request = match mode {
        // _get_httpx_client takes no params, so the sync client never reads ssl_verify
        ClientKind::Sync => ClientRequest {
            ssl_verify: None,
            shared_session: None,
        },
        // get_async_httpx_client reads ssl_verify: a boolean, or a string naming a CA bundle
        ClientKind::Asynchronous => ClientRequest {
            ssl_verify: read_params(litellm_params)?.ssl_verify,
            shared_session,
        },
    };
    Ok(Selected::Created(deps.source.client(request)?))
}

pub(super) fn wire_request(
    prepared: Prepared,
    timeout: Option<Duration>,
) -> Result<TranscriptionRequest, TranscriptionHttpError> {
    let Prepared { url, headers, data } = prepared;
    Ok(TranscriptionRequest {
        url,
        headers: validated_headers(&headers)?,
        body: wire_body(&headers, &data)?,
        timeout,
    })
}

fn validated_headers(headers: &Headers) -> Result<HeaderMap, TranscriptionHttpError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
            TranscriptionHttpError::HeaderName {
                name: name.clone(),
                source,
            }
        })?;
        let header_value =
            HeaderValue::from_str(value).map_err(|source| TranscriptionHttpError::HeaderValue {
                name: name.clone(),
                source,
            })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

// httpx's encode_request: non-Mapping data is raw content, truthy files is multipart, truthy data is a form, json is JSON
fn wire_body(
    headers: &Headers,
    data: &AudioTranscriptionRequestData,
) -> Result<TranscriptionBody, TranscriptionHttpError> {
    match (&data.data, data.files.as_ref()) {
        (AudioTranscriptionData::Bytes(_), Some(files)) if !files.is_empty() => {
            Err(TranscriptionHttpError::BytesWithFiles)
        }
        (AudioTranscriptionData::Bytes(bytes), _) => Ok(TranscriptionBody::Raw(bytes.clone())),
        (AudioTranscriptionData::Object(fields), None) => Ok(TranscriptionBody::Encoded(
            RequestBody::Json(serde_json::to_vec(fields).map_err(TranscriptionHttpError::Encode)?),
        )),
        (AudioTranscriptionData::Object(fields), Some(files)) if !files.is_empty() => {
            multipart(headers, &form_pairs(fields)?, files)
        }
        (AudioTranscriptionData::Object(fields), Some(_)) if fields.is_empty() => {
            Ok(TranscriptionBody::Encoded(RequestBody::Empty))
        }
        (AudioTranscriptionData::Object(fields), Some(_)) => form(&form_pairs(fields)?),
        // An ordered pair list is a form the caller already flattened, so it is never encoded as JSON.
        (AudioTranscriptionData::Pairs(pairs), Some(files)) if !files.is_empty() => {
            multipart(headers, &form_values(pairs)?, files)
        }
        (AudioTranscriptionData::Pairs(pairs), None) if pairs.is_empty() => {
            Ok(TranscriptionBody::Encoded(RequestBody::Empty))
        }
        (AudioTranscriptionData::Pairs(pairs), Some(_)) if pairs.is_empty() => {
            Ok(TranscriptionBody::Encoded(RequestBody::Empty))
        }
        (AudioTranscriptionData::Pairs(pairs), _) => form(&form_values(pairs)?),
    }
}

fn multipart(
    headers: &Headers,
    fields: &[(String, String)],
    files: &AudioTranscriptionFiles,
) -> Result<TranscriptionBody, TranscriptionHttpError> {
    let parts = multipart_parts(fields, files);
    // httpx keeps an explicit Content-Type and takes its boundary from it, generating a random one otherwise
    let declared = headers
        .iter()
        .rev()
        .find(|(name, _value)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_name, value)| value.as_str());
    let Some(content_type) = declared else {
        return Ok(TranscriptionBody::Encoded(RequestBody::Multipart {
            boundary: Uuid::new_v4().simple().to_string(),
            parts,
        }));
    };
    let boundary = boundary_from_content_type(content_type)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let body = encode(&boundary, &parts).map_err(TranscriptionHttpError::Multipart)?;
    // OutboundRequest keeps the declared header, and the encoded path lets a redirected multipart post follow as httpx does
    let declared_value = HeaderValue::from_str(content_type).map_err(|source| {
        TranscriptionHttpError::HeaderValue {
            name: String::from("Content-Type"),
            source,
        }
    })?;
    Ok(TranscriptionBody::Encoded(RequestBody::Bytes {
        content_type: declared_value,
        data: body,
    }))
}

fn multipart_parts(
    fields: &[(String, String)],
    files: &AudioTranscriptionFiles,
) -> Vec<MultipartPart> {
    let mut parts: Vec<MultipartPart> = fields
        .iter()
        .map(|(name, text)| MultipartPart {
            name: name.clone(),
            file_name: None,
            content_type: None,
            data: text.as_bytes().to_vec(),
        })
        .collect();
    for (name, value) in files {
        // httpx sends a named tuple's own filename and content type; a plain value gets a guessed pair
        let (file_name, content_type, data) = match value {
            AudioTranscriptionFileValue::Text(text) => (
                String::from("upload"),
                String::from("application/octet-stream"),
                text.as_bytes().to_vec(),
            ),
            AudioTranscriptionFileValue::Bytes(bytes) => (
                String::from("upload"),
                String::from("application/octet-stream"),
                bytes.clone(),
            ),
            AudioTranscriptionFileValue::File(file) => (
                file.filename.clone(),
                file.content_type.clone(),
                file.content.clone(),
            ),
        };
        parts.push(MultipartPart {
            name: name.clone(),
            file_name: Some(file_name),
            content_type: Some(content_type),
            data,
        });
    }
    parts
}

fn boundary_from_content_type(declared: &str) -> Option<String> {
    if !declared.starts_with("multipart/form-data") {
        return None;
    }
    for section in declared.split(';') {
        let trimmed = section.trim();
        let Some(prefix) = trimmed.get(.."boundary=".len()) else {
            continue;
        };
        if !prefix.eq_ignore_ascii_case("boundary=") {
            continue;
        }
        let value = trimmed.get("boundary=".len()..).unwrap_or_default();
        return Some(value.trim_matches('"').to_owned());
    }
    None
}

fn form(fields: &[(String, String)]) -> Result<TranscriptionBody, TranscriptionHttpError> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, text) in fields {
        serializer.append_pair(name, text);
    }
    let encoded = serializer.finish();
    Ok(TranscriptionBody::Encoded(RequestBody::Bytes {
        content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
        data: encoded.replace('*', "%2A").replace("%7E", "~").into_bytes(),
    }))
}

// A list repeats its key, as httpx's _iter_fields does for both forms
fn form_pairs(fields: &Object) -> Result<Vec<(String, String)>, TranscriptionHttpError> {
    let mut pairs: Vec<(String, Json)> = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let converted: Json =
            serde_json::from_value(value.clone()).map_err(TranscriptionHttpError::Encode)?;
        pairs.push((name.clone(), converted));
    }
    form_values(&pairs)
}

// The same expansion over an ordered pair list, which keeps the caller's order
fn form_values(pairs: &[(String, Json)]) -> Result<Vec<(String, String)>, TranscriptionHttpError> {
    let mut fields = Vec::new();
    for (name, value) in pairs {
        let converted = value.clone();
        match converted {
            Json::List(items) => {
                for item in items {
                    fields.push((name.clone(), field_text(name, item)?));
                }
            }
            item @ (Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::Object(_)) => {
                fields.push((name.clone(), field_text(name, item)?));
            }
        }
    }
    Ok(fields)
}

fn field_text(name: &str, value: Json) -> Result<String, TranscriptionHttpError> {
    match value {
        Json::Text(text) => Ok(text),
        Json::Number(number) => Ok(number.to_string()),
        Json::Bool(flag) => Ok(flag.to_string()),
        Json::Null => Ok(String::new()),
        Json::List(_) | Json::Object(_) => Err(TranscriptionHttpError::FormField {
            name: name.to_owned(),
        }),
    }
}

mod transport;
