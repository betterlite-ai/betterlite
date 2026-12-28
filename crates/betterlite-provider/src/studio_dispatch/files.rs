use betterlite_config::sections::studio_identity::Settings;
use betterlite_core::api::file_http_upload::plan::encoded_body;
use betterlite_core::api::file_provider_read::target::ReadOperation;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::api::studio_bindings::files::{SessionError, resumable_url};
use betterlite_core::api::studio_bindings::{error::StudioBindingError, headers};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse as Response};
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_openai::{api::file_type_records::UploadData, compatible_wire::header_map};
use betterlite_prompts::media_metadata::FileData;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_files::metadata::decode_studio_file_metadata as decode;
use betterlite_vertex::studio_files::metadata::{METADATA_BODY_LIMIT, MetadataShape};
use betterlite_vertex::studio_files::urls::{decode_delete_response as deleted, target};
use betterlite_vertex::studio_files::{RequestParams, error::StudioFilesError, plan};
use http::{HeaderMap, HeaderValue, Method};
use std::collections::BTreeMap;
use std::result::Result as StdResult;
use std::time::{Duration, TryFromFloatSecsError};
use thiserror::Error;
use url::Url;

mod tests;

pub struct StudioFiles<'client> {
    pub client: &'client ProxiedClient,
    pub settings: &'client Settings,
    pub timeout: FineTuningTimeout,
}

#[derive(Debug, Error)]
pub enum StudioFileError {
    #[error(transparent)]
    Leaf(#[from] StudioFilesError),
    #[error(transparent)]
    Binding(#[from] StudioBindingError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("Invalid Studio file URL")]
    Url(#[from] url::ParseError),
    #[error("Invalid upload header")]
    Header(#[from] http::Error),
    #[error("Could not encode file upload")]
    Encode(#[from] serde_json::Error),
    #[error("Studio file transport failed")]
    Transport(#[from] TransportError),
    #[error("Invalid Studio file timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error("Gemini file listing is unsupported")]
    List,
}
impl StudioFileError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Http { status, .. } => *status,
            Self::List => 400,
            Self::Leaf(_)
            | Self::Binding(_)
            | Self::Session(_)
            | Self::Url(_)
            | Self::Header(_)
            | Self::Encode(_)
            | Self::Transport(_)
            | Self::Timeout(_) => 500,
        }
    }
}
type Result<T> = StdResult<T, StudioFileError>;
impl StudioFiles<'_> {
    pub async fn upload(
        &self,
        file: &FileData,
        params: &RequestParams,
        now: i64,
        local: &LocalTimeContext,
    ) -> Result<FileObject> {
        let base = params.api_base.as_deref();
        let start = plan::complete_upload_url(base, None, params, self.settings)?;
        let stages = plan::create_file_plan(Some(file), &start, now)?;
        let initial = stages.initial_request;
        let url = Url::parse(&initial.url)?;
        let key = params.api_key.as_ref();
        let auth = plan::validate_environment(&initial.headers, key, self.settings)?;
        let headers = headers::header_map(&auth)?;
        let body = RequestBody::Json(encoded_body(&initial.data)?);
        let opened = self.send(Method::POST, url.clone(), headers, body).await?;
        let session = resumable_url(&url, &opened.headers)?;
        let upload = stages.upload_request;
        let bytes = match upload.data {
            UploadData::Bytes(content) => content,
            other @ (UploadData::Provider(_) | UploadData::Text(_)) => encoded_body(&other)?,
        };
        let payload = RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/octet-stream"),
            data: bytes,
        };
        let extra = header_map(&upload.headers)?;
        let result = self.send(Method::POST, session, extra, payload).await?;
        Ok(decode(&result.body, MetadataShape::Create, local)?)
    }

    pub async fn read(
        &self,
        operation: ReadOperation<'_>,
        params: &RequestParams,
        local: &LocalTimeContext,
    ) -> Result<FileObject> {
        let ReadOperation::Retrieve { file_id } = operation else {
            return Err(StudioFileError::List);
        };
        let address = target(file_id, params, self.settings, true)?;
        let reply = self.resource(Method::GET, &address.url, params).await?;
        Ok(decode(&reply.body, MetadataShape::Retrieve, local)?)
    }

    pub async fn delete(&self, file_id: &str, params: &RequestParams) -> Result<FileDeleted> {
        let address = target(file_id, params, self.settings, false)?;
        let reply = self.resource(Method::DELETE, &address.url, params).await?;
        Ok(deleted(reply.status, Some(&address.url), &reply.body)?)
    }

    async fn resource(&self, method: Method, url: &str, auth: &RequestParams) -> Result<Response> {
        let key = auth.api_key.as_ref();
        let fields = plan::validate_environment(&BTreeMap::new(), key, self.settings)?;
        let headers = headers::header_map(&fields)?;
        self.send(method, Url::parse(url)?, headers, RequestBody::Empty)
            .await
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<Response> {
        let seconds = match self.timeout {
            FineTuningTimeout::Seconds(value) => Some(value),
            FineTuningTimeout::Structured(values) => values.read,
        };
        let deadline = seconds
            .map(Duration::try_from_secs_f64)
            .transpose()?
            .unwrap_or(self.client.limits.read_timeout);
        let request = OutboundRequest {
            method,
            url,
            headers,
            query: Vec::new(),
            body,
            deadline,
        };
        let limit = self.client.limits.body_bytes.min(METADATA_BODY_LIMIT);
        let reply = self.client.send(request).await?.buffered(limit).await?;
        if !(200..300).contains(&reply.status) {
            return Err(StudioFileError::Http {
                status: reply.status,
                message: str::from_utf8(&reply.body)
                    .map_or_else(|error| error.to_string(), str::to_owned),
            });
        }
        Ok(reply)
    }
}
