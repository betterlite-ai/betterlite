pub mod hooks;
mod jobs;

use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_openai::api::batch_records::{CreateBatchRequest, WireDecodeLimits};
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_openai::mistral_batches::transformation::{create_batch, to_batch_object};
use betterlite_openai::mistral_files::{
    decode::decode_mistral_resource,
    transformation::{self as files, FileUploadRequest},
};
use betterlite_openai::xai_batches::transformation::OpenAiBatchListResponse;
use betterlite_openai::xai_files::{self, FilesTarget, decode_file_reply};

use crate::operation::{CallResult, Operation};
use crate::routes::CallType;
use betterlite_context::call_context::{CallContext, CallInputs};
use std::time::SystemTime;

use super::resources::{read_resource, xai_batches};
use super::{
    Address, ChatDeployment, Config, Dispatch, HeaderMap, Headers, Method, NativeError,
    ProxiedClient, Read, RequestBody, UpstreamResponse, Utc, Uuid, auth_headers, header_map,
    resource, send,
};

pub struct Runtime<'call> {
    pub client: &'call ProxiedClient,
    pub config: &'call Config,
    pub limits: WireDecodeLimits,
}

#[derive(Clone, Copy)]
pub enum Action<'request> {
    Upload(&'request FileUploadRequest),
    Delete(&'request str),
    // the file collection, with the purpose filter the caller asked for
    List(Option<&'request str>),
    Read(FilesTarget<'request>),
    Create(&'request CreateBatchRequest),
    Retrieve(&'request str),
    Cancel(&'request str),
    Batches(Option<&'request str>, Option<i64>),
    Results(&'request str),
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

#[derive(Clone, Copy)]
enum ReplyKind {
    File,
    List,
    Deleted,
    Batch,
    Bytes,
}

const fn reply_kind(action: Action<'_>) -> ReplyKind {
    match action {
        Action::Upload(_) | Action::Read(FilesTarget::File(_)) => ReplyKind::File,
        Action::List(_) | Action::Read(FilesTarget::Collection) => ReplyKind::List,
        Action::Delete(_) => ReplyKind::Deleted,
        Action::Create(_) | Action::Retrieve(_) => ReplyKind::Batch,
        Action::Read(FilesTarget::Content(_))
        | Action::Cancel(_)
        | Action::Batches(..)
        | Action::Results(_) => ReplyKind::Bytes,
    }
}

pub async fn native(
    dispatch: &Dispatch,
    id: &str,
    action: Action<'_>,
    runtime: &Runtime<'_>,
) -> Result<Response, NativeError> {
    let request = super::dispatch::Request {
        model_id: id.to_owned(),
        config: Some(runtime.config.clone()),
        client: Some(runtime.client.clone()),
        limits: Some(runtime.limits),
        action: super::dispatch::Action::from_native(action),
    };
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: false,
    });
    match dispatch
        .execute(Operation::XaiMistralNative(request), &context)
        .await
        .map_err(NativeError::Dispatch)?
    {
        CallResult::XaiMistralNative(super::dispatch::Result::Files(response)) => Ok(response),
        CallResult::XaiMistralNative(
            super::dispatch::Result::Ocr(_)
            | super::dispatch::Result::RealtimeSession(_)
            | super::dispatch::Result::RealtimeEvent { .. },
        ) => Err(NativeError::Unsupported),
        _ => Err(NativeError::Unsupported),
    }
}

pub(super) async fn native_direct(
    dispatch: &Dispatch,
    id: &str,
    action: Action<'_>,
    runtime: &Runtime<'_>,
) -> Result<Response, NativeError> {
    let target = dispatch.deployment(id)?;
    let xai = target.litellm_model.starts_with("xai/");
    if xai
        && !matches!(
            action,
            Action::Upload(_) | Action::Delete(_) | Action::List(_) | Action::Read(_)
        )
    {
        let (service, context) = xai_batches(
            dispatch,
            id,
            runtime.config,
            runtime.client.clone(),
            runtime.limits,
        )?;
        return jobs::execute(&service, context, action).await;
    }
    let now = Utc::now().timestamp();
    let kind = reply_kind(action);
    let reply = transfer(dispatch, id, action, runtime, now).await?;
    let status = reply.status;
    let headers = reply.headers.clone();
    let body = decode(reply, kind, xai, now, &runtime.limits)?;
    Ok(Response {
        status,
        headers,
        body,
    })
}

async fn transfer(
    dispatch: &Dispatch,
    id: &str,
    action: Action<'_>,
    runtime: &Runtime<'_>,
    now: i64,
) -> Result<UpstreamResponse, NativeError> {
    let target = dispatch.deployment(id)?;
    let config = runtime.config;
    Ok(match action {
        Action::List(purpose) => {
            read_resource(dispatch, id, Read::List(purpose), config, runtime.client).await?
        }
        Action::Read(file) => {
            read_resource(dispatch, id, Read::File(file), config, runtime.client).await?
        }
        Action::Delete(file) => {
            let address = resource(target, Read::File(FilesTarget::File(file)), config)?
                .ok_or(NativeError::Unsupported)?;
            let body = RequestBody::Empty;
            send(target, runtime.client, address, Method::DELETE, body).await?
        }
        Action::Upload(data) => send_upload(target, data, config, now, runtime).await?,
        Action::Cancel(_) | Action::Batches(..) | Action::Results(_) => {
            return Err(NativeError::Unsupported);
        }
        Action::Retrieve(job) => {
            read_resource(dispatch, id, Read::Batch(job), config, runtime.client).await?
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

async fn send_upload(
    target: &ChatDeployment,
    data: &FileUploadRequest,
    config: &Config,
    now: i64,
    runtime: &Runtime<'_>,
) -> Result<UpstreamResponse, NativeError> {
    let (address, parts) = upload(target, data, config, now)?.ok_or(NativeError::Unsupported)?;
    let body = RequestBody::Multipart {
        boundary: Uuid::new_v4().simple().to_string(),
        parts,
    };
    send(target, runtime.client, address, Method::POST, body).await
}

fn batch(
    target: &ChatDeployment,
    model: &str,
    data: &CreateBatchRequest,
    config: &Config,
) -> Result<(Address, RequestBody), NativeError> {
    let settings = &config.sections.mistral_resources;
    let base = Some(target.api_base.as_str()).filter(|url| !url.is_empty());
    let plan = create_batch(data, model, base, settings)?;
    let auth = auth_headers(&Headers::new(), target.api_key.as_ref(), settings)?;
    let body = RequestBody::Json(serde_json::to_vec(&plan.body)?);
    Ok(((plan.url, header_map(&auth)?, Vec::new()), body))
}

fn upload(
    target: &ChatDeployment,
    data: &FileUploadRequest,
    config: &Config,
    now: i64,
) -> Result<Option<(Address, Vec<MultipartPart>)>, NativeError> {
    let Some((mut url, headers, query)) =
        resource(target, Read::File(FilesTarget::Collection), config)?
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
    Ok(Some(((url, headers, query), parts)))
}

fn decode(
    reply: UpstreamResponse,
    kind: ReplyKind,
    xai: bool,
    now: i64,
    limits: &WireDecodeLimits,
) -> Result<Reply, NativeError> {
    if reply.status >= 400 {
        return Ok(Reply::Bytes(reply.body));
    }
    let bytes = &reply.body;
    let output = match kind {
        ReplyKind::File => {
            let record = if xai {
                decode_file_reply(&reply, limits, |item| xai_files::to_file_object(&item, now))?
            } else {
                files::to_file_object(&decode_mistral_resource(bytes, limits)?, now)
            };
            Reply::File(Box::new(record))
        }
        ReplyKind::List => Reply::List(if xai {
            decode_file_reply(&reply, limits, |page| xai_files::to_file_list(&page, now))?
        } else {
            files::to_file_list(&decode_mistral_resource(bytes, limits)?, now)
        }),
        ReplyKind::Deleted => Reply::Deleted(if xai {
            decode_file_reply(&reply, limits, |item| xai_files::to_file_deleted(&item))?
        } else {
            files::to_file_deleted(&decode_mistral_resource(bytes, limits)?)
        }),
        ReplyKind::Batch => Reply::Batch(Box::new(to_batch_object(&decode_mistral_resource(
            bytes, limits,
        )?))),
        ReplyKind::Bytes => Reply::Bytes(reply.body),
    };
    Ok(output)
}

pub trait OcrTranslations: Sized {
    const HANDLERS: [(CallType, Self); 2];
}
