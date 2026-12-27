mod wire;
use super::fields::{http_headers, opt_text, secret_headers, text_at};
use super::{
    Executor, RequestMap, SessionState, convert,
    error::{self, EndpointError, internal, status},
};
use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind as Kind, VideoReply, VideoUpload,
};
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::multipart::MultipartPart as HttpPart;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;
use betterlite_openai::openai_video_identifiers::multipart::{MediaBody, MultipartPart};
use betterlite_openai::video_edits::response as edits;
use betterlite_openai::videos::config::{VideoCredentials, validate_environment};
use betterlite_openai::videos::{create, list, remix, reply, status};
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_video::executor::{VideoEntries, VideoEntry, video_executors};
use http::HeaderMap;
use secrecy::SecretString;
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, sync::Arc};
struct Video(Arc<SessionState>, Kind);
pub(super) fn routes(state: &Arc<SessionState>) -> Vec<(String, Executor)> {
    let entry = |kind| Arc::new(Video(Arc::clone(state), kind));
    video_executors(VideoEntries {
        generation: entry(Kind::Generation),
        list: entry(Kind::List),
        status: entry(Kind::Status),
        content: entry(Kind::Content),
        remix: entry(Kind::Remix),
        create_character: entry(Kind::CreateCharacter),
        get_character: entry(Kind::GetCharacter),
        edit: entry(Kind::Edit),
        extension: entry(Kind::Extension),
    })
}
#[async_trait]
impl VideoEntry for Video {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        self.request(args).await.map_err(|error| error.class())
    }
}
impl Video {
    async fn request(&self, args: VideoCallArgs) -> Result<VideoReply, GenericError> {
        let mut fields: RequestMap = convert(&args.fields)?;
        let upload = args.uploads.into_iter().next();
        let custom = opt_text(&mut fields, "custom_llm_provider")?;
        let mock = fields
            .shift_remove("mock_response")
            .filter(|value| !matches!(value, Json::Null));
        if let Some(answer) = mock_answer(self.1, mock.as_ref())? {
            return Ok(VideoReply::Json(convert(&answer)?));
        }
        let (outbound, provider, model) =
            wire::prepare(self.1, &self.0, fields, custom.as_deref(), upload)?;
        let sent = self.0.client.send_buffered(outbound);
        let response = sent.await.map_err(internal)?;
        if response.status >= 400 && !matches!(self.1, Kind::Content | Kind::List) {
            let mode = if self.1 == Kind::Status {
                error::UpstreamMode::Raw
            } else {
                error::UpstreamMode::Wrapped
            };
            return Err(error::upstream(&response, &model, &self.0.redactor, mode));
        }
        answer(self.1, &provider, &model, response.body)
    }
}
fn mock_answer(kind: Kind, mock: Option<&Json>) -> Result<Option<Json>, GenericError> {
    let Some(value) = mock else {
        return Ok(None);
    };
    let json = match kind {
        Kind::Content => return Ok(None),
        Kind::List => typed_mock::<Vec<reply::VideoObject>>(value)?,
        Kind::CreateCharacter | Kind::GetCharacter => typed_mock::<edits::CharacterObject>(value)?,
        Kind::Generation | Kind::Status | Kind::Remix | Kind::Edit | Kind::Extension => {
            typed_mock::<reply::VideoObject>(value)?
        }
    };
    Ok(Some(json))
}
fn typed_mock<T>(value: &Json) -> Result<Json, GenericError>
where
    T: DeserializeOwned + Serialize,
{
    let decoded: Json = match value {
        Json::Text(text) => serde_json::from_str(text).map_err(EndpointError::Invalid)?,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            value.clone()
        }
    };
    let item: T = convert(&decoded)?;
    convert(&item)
}
fn answer(
    kind: Kind,
    provider: &str,
    model: &str,
    body: Vec<u8>,
) -> Result<VideoReply, GenericError> {
    let json = match kind {
        Kind::Content => return Ok(VideoReply::Bytes(body)),
        Kind::Generation => {
            convert(&create::create_response(model, &body, Some(provider)).map_err(internal)?)?
        }
        Kind::List => return list_answer(&body, provider),
        Kind::Status => {
            convert(&status::status_response(&body, Some(provider)).map_err(internal)?)?
        }
        Kind::Remix => convert(&remix::remix_response(&body, Some(provider)).map_err(internal)?)?,
        Kind::CreateCharacter | Kind::GetCharacter => {
            convert(&edits::decode_character_reply(&body).map_err(internal)?)?
        }
        Kind::Edit | Kind::Extension => {
            let parsed = edits::VideoReply {
                body: &body,
                custom_llm_provider: Some(provider),
                request_data: None,
            };
            convert(&edits::transform_video_response(&parsed).map_err(internal)?)?
        }
    };
    Ok(VideoReply::Json(json))
}
fn provider_or_default(custom: Option<&str>, decoded: Option<String>) -> String {
    custom
        .map(str::to_owned)
        .or(decoded)
        .unwrap_or_else(|| String::from("openai"))
}
fn choose(
    kind: Kind,
    fields: &RequestMap,
    custom: Option<&str>,
) -> Result<(String, String), GenericError> {
    let model = text_at(fields, "model")?.unwrap_or_default();
    if kind == Kind::Generation {
        let raw = Some(model.as_str())
            .filter(|text| !text.is_empty())
            .unwrap_or("sora-2");
        let (wire, prefix) = match raw.split_once('/') {
            Some((head, tail)) if custom.is_none() || custom == Some(head) => {
                (tail.to_owned(), Some(head.to_owned()))
            }
            Some(_) | None => (raw.to_owned(), None),
        };
        return Ok((provider_or_default(custom, prefix), wire));
    }
    let decoded = match kind {
        Kind::Status | Kind::Content | Kind::Remix | Kind::Edit | Kind::Extension => {
            let video = text_at(fields, "video_id")?.unwrap_or_default();
            decode_video_id_with_provider(&video)
                .custom_llm_provider
                .filter(|provider| !provider.is_empty())
        }
        Kind::Generation | Kind::List | Kind::CreateCharacter | Kind::GetCharacter => None,
    };
    let provider = provider_or_default(custom, decoded);
    let prefix = format!("{provider}/");
    let wire = model.strip_prefix(&prefix).unwrap_or(&model).to_owned();
    Ok((provider, wire))
}
fn check_provider(kind: Kind, provider: &str, model: &str) -> Result<(), GenericError> {
    let id = provider
        .parse::<ProviderId>()
        .map_err(|_invalid| status(Some(400), unknown_message(kind, provider)))?;
    let selected = get_provider_video_config(matches!(kind, Kind::Generation).then_some(model), id)
        .map_err(|error| status(Some(400), error.to_string()))?;
    if matches!(&selected, Some(VideoConfigTag::OpenAi)) {
        return Ok(());
    }
    let message =
        if selected.is_some() && matches!(kind, Kind::Generation | Kind::List | Kind::Remix) {
            format!("no video config is installed for '{provider}'")
        } else {
            unsupported_message(kind, provider)
        };
    Err(status(Some(400), message))
}
fn unknown_message(kind: Kind, provider: &str) -> String {
    if matches!(kind, Kind::Generation | Kind::Status | Kind::Content) {
        format!("'{provider}' is not a valid LlmProviders")
    } else {
        format!("\"{provider}\" is not a provider betterlite knows")
    }
}
fn unsupported_message(kind: Kind, provider: &str) -> String {
    match kind {
        Kind::Generation => format!("video generation is not supported for {provider}"),
        Kind::List => format!("video list is not supported for {provider}"),
        Kind::Status => format!("video status is not supported for {provider}"),
        Kind::Content => format!("video support download is not supported for {provider}"),
        Kind::Remix => format!("video remix is not supported for {provider}"),
        Kind::CreateCharacter => format!("video create character is not supported for {provider}"),
        Kind::GetCharacter => format!("video get character is not supported for {provider}"),
        Kind::Edit => format!("video edit is not supported for {provider}"),
        Kind::Extension => format!("video extension is not supported for {provider}"),
    }
}
fn headers(
    state: &SessionState,
    explicit_key: Option<SecretString>,
    caller: BTreeMap<String, String>,
) -> Result<HeaderMap, GenericError> {
    let credentials = VideoCredentials {
        api_key: explicit_key,
        params_api_key: None,
        global_api_key: state.globals.api_key.clone(),
        openai_key: None,
        environment_api_key: state.defaults.api_keys.first().cloned(),
    };
    let mut configured = validate_environment(BTreeMap::new(), &credentials);
    configured.extend(secret_headers(caller));
    http_headers(configured)
}
fn json_body<T>(value: &T) -> Result<RequestBody, GenericError>
where
    T: Serialize,
{
    Ok(RequestBody::Json(
        serde_json::to_vec(value).map_err(EndpointError::Invalid)?,
    ))
}
fn field_parts<S>(fields: &S) -> Result<Vec<HttpPart>, GenericError>
where
    S: Serialize,
{
    let map: RequestMap = convert(fields)?;
    let mut parts = Vec::with_capacity(map.len());
    for (name, value) in map {
        let data = if let Json::Text(text) = &value {
            text.as_bytes().to_vec()
        } else {
            serde_json::to_vec(&value).map_err(EndpointError::Invalid)?
        };
        parts.push(HttpPart {
            name,
            file_name: None,
            content_type: None,
            data,
        });
    }
    Ok(parts)
}
fn media_part(
    part: MultipartPart<'_>,
    upload: Option<&VideoUpload>,
) -> Result<HttpPart, GenericError> {
    let MultipartPart {
        field,
        filename,
        content_type,
        body,
    } = part;
    let chosen_name = upload
        .map(|file| file.filename.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(&filename)
        .to_owned();
    let chosen_type = upload
        .and_then(|file| file.content_type.as_deref())
        .filter(|kind| !kind.is_empty())
        .unwrap_or(content_type)
        .to_owned();
    Ok(HttpPart {
        name: field,
        file_name: Some(chosen_name),
        content_type: Some(chosen_type),
        data: media_bytes(body)?,
    })
}
fn media_bytes(body: MediaBody<'_>) -> Result<Vec<u8>, GenericError> {
    match body {
        MediaBody::Bytes(bytes) => Ok(bytes.to_vec()),
        MediaBody::Text(text) => Ok(text.as_bytes().to_vec()),
        MediaBody::Stream { reader, .. } => {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).map_err(internal)?;
            Ok(bytes)
        }
    }
}
fn list_answer(body: &[u8], provider: &str) -> Result<VideoReply, GenericError> {
    let fields: RequestMap = serde_json::from_slice(body).map_err(internal)?;
    // The typed list would synthesize data: [] on a provider error envelope.
    if !fields.contains_key("data") {
        return Ok(VideoReply::Json(convert(&fields)?));
    }
    let page = list::list_response(body, Some(provider)).map_err(internal)?;
    Ok(VideoReply::Json(convert(&page)?))
}
