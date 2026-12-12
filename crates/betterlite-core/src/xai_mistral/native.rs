mod jobs;
use super::{
    Address, ChatDeployment, Config, Dispatch, FilesTarget, HeaderMap, Headers, Method,
    NativeError, ProxiedClient, Read, RequestBody, UpstreamResponse, Utc, Uuid, WireDecodeLimits,
    auth_headers, header_map, resource, send,
};
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_openai::api::batch_records::CreateBatchRequest;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_openai::mistral_batches::transformation::{create_batch, to_batch_object};
use betterlite_openai::mistral_files::{
    decode::decode_mistral_resource,
    transformation::{self as files, FileUploadRequest},
};
use betterlite_openai::xai_batches::transformation::OpenAiBatchListResponse;
use betterlite_openai::xai_files::{self, decode_file_reply};

type Error = Box<dyn std::error::Error + Send + Sync>;
pub struct Runtime<'call> {
    pub client: &'call ProxiedClient,
    pub config: &'call Config,
    pub limits: WireDecodeLimits,
}

#[derive(Clone, Copy)]
pub enum Action<'a> {
    Upload(&'a FileUploadRequest),
    Delete(&'a str),
    Read(FilesTarget<'a>),
    Create(&'a CreateBatchRequest),
    Retrieve(&'a str),
    Cancel(&'a str),
    Batches(Option<&'a str>, Option<i64>),
    Results(&'a str),
}

pub struct Response {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Reply,
}
pub enum Reply {
    File(Box<FileObject>),
    Deleted(FileDeleted),
    List(Vec<FileObject>),
    Bytes(Vec<u8>),
    Batch(Box<BatchObject>),
    Batches(Box<OpenAiBatchListResponse>),
}

impl Dispatch {
    pub async fn native(
        &self,
        id: &str,
        action: Action<'_>,
        runtime: &Runtime<'_>,
    ) -> Result<Response, NativeError> {
        let target = self.deployment(id)?;
        let xai = target.litellm_model.starts_with("xai/");
        if xai
            && !matches!(
                action,
                Action::Upload(_) | Action::Delete(_) | Action::Read(_)
            )
        {
            let (service, context) =
                self.xai_batches(id, runtime.config, runtime.client.clone(), runtime.limits)?;
            return jobs::execute(&service, context, action)
                .await
                .map_err(NativeError::Request);
        }
        let now = Utc::now().timestamp();
        let reply = self.transfer(id, action, runtime, now).await?;
        let status = reply.status;
        let headers = reply.headers.clone();
        let body = decode(reply, action, xai, now, &runtime.limits)?;
        Ok(Response {
            status,
            headers,
            body,
        })
    }
    async fn transfer(
        &self,
        id: &str,
        action: Action<'_>,
        runtime: &Runtime<'_>,
        now: i64,
    ) -> Result<UpstreamResponse, NativeError> {
        let target = self.deployment(id)?;
        let config = runtime.config;
        Ok(match action {
            Action::Read(file) => {
                self.read_resource(id, Read::File(file), config, runtime.client)
                    .await?
            }
            Action::Delete(file) => {
                let address = resource(target, Read::File(FilesTarget::File(file)), config)?
                    .ok_or(NativeError::Unsupported)?;
                let body = RequestBody::Empty;
                send(target, runtime.client, address, Method::DELETE, body).await?
            }
            Action::Upload(data) => {
                let (address, parts) =
                    upload(target, data, config, now)?.ok_or(NativeError::Unsupported)?;
                let body = RequestBody::Multipart {
                    boundary: Uuid::new_v4().simple().to_string(),
                    parts,
                };
                send(target, runtime.client, address, Method::POST, body).await?
            }
            Action::Cancel(_) | Action::Batches(..) | Action::Results(_) => {
                return Err(NativeError::Unsupported);
            }
            Action::Retrieve(job) => {
                self.read_resource(id, Read::Batch(job), config, runtime.client)
                    .await?
            }
            Action::Create(data) => {
                let model = target
                    .litellm_model
                    .strip_prefix("mistral/")
                    .ok_or(NativeError::Unsupported)?;
                let (address, body) = batch(target, model, data, config)?;
                send(target, runtime.client, address, Method::POST, body).await?
            }
        })
    }
}

fn batch(
    target: &ChatDeployment,
    model: &str,
    data: &CreateBatchRequest,
    config: &Config,
) -> Result<(Address, RequestBody), Error> {
    let settings = &config.sections.mistral_resources;
    let base = Some(target.api_base.as_str()).filter(|url| !url.is_empty());
    let plan = create_batch(data, model, base, settings)?;
    let auth = auth_headers(&Headers::new(), target.api_key.as_ref(), settings)?;
    let body = RequestBody::Json(serde_json::to_vec(&plan.body)?);
    Ok(((plan.url, header_map(&auth)?), body))
}

fn upload(
    target: &ChatDeployment,
    data: &FileUploadRequest,
    config: &Config,
    now: i64,
) -> Result<Option<(Address, Vec<MultipartPart>)>, Error> {
    let Some((mut url, headers)) = resource(target, Read::File(FilesTarget::Collection), config)?
    else {
        return Ok(None);
    };
    let parts = if target.litellm_model.starts_with("xai/") {
        xai_files::create_upload(Some(&data.file), data.purpose.as_deref(), now)?
    } else {
        let base = Some(target.api_base.as_str()).filter(|value| !value.is_empty());
        let plan = files::create_upload(data, now, base, &config.sections.mistral_resources)?;
        url = plan.url;
        vec![
            MultipartPart {
                name: "file".to_owned(),
                file_name: Some(plan.filename),
                content_type: Some(plan.content_type),
                data: plan.content,
            },
            MultipartPart {
                name: "purpose".to_owned(),
                file_name: None,
                content_type: None,
                data: plan.purpose.wire_name().as_bytes().to_vec(),
            },
        ]
    };
    Ok(Some(((url, headers), parts)))
}

fn decode(
    reply: UpstreamResponse,
    action: Action<'_>,
    xai: bool,
    now: i64,
    limits: &WireDecodeLimits,
) -> Result<Reply, Error> {
    if reply.status >= 400 {
        return Ok(Reply::Bytes(reply.body));
    }
    let bytes = &reply.body;
    let output = match action {
        Action::Upload(_) | Action::Read(FilesTarget::File(_)) => {
            let record = if xai {
                decode_file_reply(&reply, limits, |item| xai_files::to_file_object(&item, now))?
            } else {
                files::to_file_object(&decode_mistral_resource(bytes, limits)?, now)
            };
            Reply::File(Box::new(record))
        }
        Action::Read(FilesTarget::Collection) => Reply::List(if xai {
            decode_file_reply(&reply, limits, |page| xai_files::to_file_list(&page, now))?
        } else {
            files::to_file_list(&decode_mistral_resource(bytes, limits)?, now)
        }),
        Action::Delete(_) => Reply::Deleted(if xai {
            decode_file_reply(&reply, limits, |item| xai_files::to_file_deleted(&item))?
        } else {
            files::to_file_deleted(&decode_mistral_resource(bytes, limits)?)
        }),
        Action::Create(_) | Action::Retrieve(_) => Reply::Batch(Box::new(to_batch_object(
            &decode_mistral_resource(bytes, limits)?,
        ))),
        Action::Read(FilesTarget::Content(_))
        | Action::Cancel(_)
        | Action::Batches(..)
        | Action::Results(_) => Reply::Bytes(reply.body),
    };
    Ok(output)
}

use super::Json;
use crate::routes::CallType;
use betterlite_openai::realtime::{connect::RealtimeConnectSettings, logging::RealtimeLogger};
use betterlite_openai::xai_realtime::{
    connect::{XaiRealtimeConnection, prepare_connection},
    session::patch_outgoing_session,
};

pub trait OcrTranslations: Sized {
    const HANDLERS: [(CallType, Self); 2];
}
impl Dispatch {
    pub fn ocr<T>(&self, id: &str, kind: CallType) -> Result<T, NativeError>
    where
        T: OcrTranslations,
    {
        if !self.deployment(id)?.litellm_model.starts_with("mistral/") {
            return Err(NativeError::Unsupported);
        }
        T::HANDLERS
            .into_iter()
            .find(|(registered, _)| *registered == kind)
            .map(|(_, handler)| handler)
            .ok_or(NativeError::Unsupported)
    }

    pub fn xai_session(&self, id: &str, session: Json) -> Result<Json, NativeError> {
        if !self.deployment(id)?.litellm_model.starts_with("xai/") {
            return Err(NativeError::Unsupported);
        }
        Ok(patch_outgoing_session(session))
    }

    pub fn xai_connection(
        &self,
        id: &str,
        settings: &RealtimeConnectSettings<'_>,
        logger: &mut dyn RealtimeLogger,
    ) -> Result<XaiRealtimeConnection, NativeError> {
        let target = self.deployment(id)?;
        let model = target
            .litellm_model
            .strip_prefix("xai/")
            .ok_or(NativeError::Unsupported)?;
        let base = Some(target.api_base.as_str()).filter(|value| !value.is_empty());
        let selected = RealtimeConnectSettings {
            model,
            api_base: base.or(settings.api_base),
            api_key: target.api_key.as_ref().or(settings.api_key),
            ..*settings
        };
        prepare_connection(&selected, logger).map_err(|error| NativeError::Request(Box::new(error)))
    }
}
