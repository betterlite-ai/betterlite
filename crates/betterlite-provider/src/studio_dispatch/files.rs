use std::collections::BTreeMap;
use std::time::{Duration, TryFromFloatSecsError};

use betterlite_config::sections::studio_identity::Settings;
use betterlite_core::api::file_http_upload::plan::encoded_body;
use betterlite_core::api::file_provider_read::target::ReadOperation;
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::api::studio_bindings::error::StudioBindingError;
use betterlite_core::api::studio_bindings::files::{SessionError, resumable_url};
use betterlite_core::api::studio_bindings::headers;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::file_type_records::UploadData;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::{FileDeleted, FileObject, FileUpload};
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_files::RequestParams;
use betterlite_vertex::studio_files::error::StudioFilesError;
use betterlite_vertex::studio_files::metadata::{
    METADATA_BODY_LIMIT, MetadataShape, decode_studio_file_metadata,
};
use betterlite_vertex::studio_files::plan::{
    complete_upload_url, create_file_plan, validate_environment,
};
use betterlite_vertex::studio_files::urls::{decode_delete_response, target};
use http::{HeaderMap, HeaderValue, Method};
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
    #[error(transparent)]
    Provider(#[from] FilesError),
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
            Self::Provider(FilesError::Status(detail)) => detail.status,
            Self::Leaf(StudioFilesError::DeleteFailed { status, .. }) => *status,
            Self::List => 400,
            Self::Leaf(_)
            | Self::Binding(_)
            | Self::Session(_)
            | Self::Provider(_)
            | Self::Url(_)
            | Self::Header(_)
            | Self::Encode(_)
            | Self::Transport(_)
            | Self::Timeout(_) => 500,
        }
    }
}

impl StudioFiles<'_> {
    pub async fn upload(
        &self,
        file: FileUpload,
        params: &RequestParams,
        now: i64,
        local: &LocalTimeContext,
    ) -> Result<FileObject, StudioFileError> {
        let start = complete_upload_url(
            params.api_base.as_deref(),
            params.api_key.as_ref(),
            params,
            self.settings,
        )?;
        let data = FileData::Tuple3 {
            filename: file.filename,
            content: FileBody::Bytes(file.data),
            content_type: file.content_type,
        };
        let plan = create_file_plan(Some(&data), &start, now)?;
        let initial = plan.initial_request;
        let url = Url::parse(&initial.url)?;
        let auth = validate_environment(&initial.headers, params.api_key.as_ref(), self.settings)?;
        let headers = headers::header_map(&auth)?;
        let body = RequestBody::Json(encoded_body(&initial.data)?);
        let opened = self.send(Method::POST, url.clone(), headers, body).await?;
        StatusError::check(opened.status, &opened.body)?;
        let session = resumable_url(&url, &opened.headers)?;
        let upload = plan.upload_request;
        let bytes = match upload.data {
            UploadData::Bytes(content) => content,
            other @ (UploadData::Provider(_) | UploadData::Text(_)) => encoded_body(&other)?,
        };
        let payload = RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/octet-stream"),
            data: bytes,
        };
        let result = self
            .send(Method::POST, session, header_map(&upload.headers)?, payload)
            .await?;
        StatusError::check(result.status, &result.body)?;
        Ok(decode_studio_file_metadata(
            &result.body,
            MetadataShape::Create,
            local,
        )?)
    }

    pub async fn read(
        &self,
        operation: ReadOperation<'_>,
        params: &RequestParams,
        local: &LocalTimeContext,
    ) -> Result<FileObject, StudioFileError> {
        let ReadOperation::Retrieve { file_id } = operation else {
            return Err(StudioFileError::List);
        };
        let address = target(file_id, params, self.settings, true)?;
        let reply = self.resource(Method::GET, &address.url, params).await?;
        StatusError::check(reply.status, &reply.body)?;
        Ok(decode_studio_file_metadata(
            &reply.body,
            MetadataShape::Retrieve,
            local,
        )?)
    }

    pub async fn delete(
        &self,
        file_id: &str,
        credentials: DeleteParams<'_>,
    ) -> Result<FileDeleted, StudioFileError> {
        let params = RequestParams {
            api_key: credentials.api_key.cloned(),
            api_base: credentials.api_base.map(str::to_owned),
        };
        let address = target(file_id, &params, self.settings, false)?;
        let reply = self.resource(Method::DELETE, &address.url, &params).await?;
        Ok(decode_delete_response(
            reply.status,
            Some(&address.url),
            &reply.body,
        )?)
    }

    async fn resource(
        &self,
        method: Method,
        url: &str,
        params: &RequestParams,
    ) -> Result<UpstreamResponse, StudioFileError> {
        let auth = validate_environment(&BTreeMap::new(), params.api_key.as_ref(), self.settings)?;
        self.send(
            method,
            Url::parse(url)?,
            headers::header_map(&auth)?,
            RequestBody::Empty,
        )
        .await
    }

    async fn send(
        &self,
        method: Method,
        url: Url,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<UpstreamResponse, StudioFileError> {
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
        let active = self.client.send(request).await?;
        Ok(active.buffered(limit).await?)
    }
}
