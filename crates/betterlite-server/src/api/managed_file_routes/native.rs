use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_provider_cancel::http::sdk_timeout;
use betterlite_core::api::file_content_stream::target::{ContentOperation, ContentReply};
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer, ReadOperation};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::dispatch::{Dispatch, NoRules, error::DispatchError, log::TracingCallLog};
use betterlite_core::xai_mistral::dispatch::{self, Action, Request, Result as NativeResult};
use betterlite_core::xai_mistral::native::{Reply, Response};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::sdk::TimeoutError;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError, OpenAiDefaults};
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::{BinaryContent, FileCreate, FileDeleted, FileObject};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_provider::api::file_provider_selection::FileProviderConfig as Provider;
use betterlite_provider::operation::OperationError;
use betterlite_provider::studio_dispatch::files::{StudioFileError, StudioFiles};
use betterlite_provider::vertex_service_dispatch::{
    Services, VertexServicePrepared, VertexServiceResult,
    files::{FileOperation, run_file},
    native::NativeError,
};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_files::RequestParams;
use betterlite_vertex::token_cache::CredentialCache;
use chrono::{DateTime, FixedOffset, Utc};
use jiff::tz::TimeZone;
use std::{result::Result as StdResult, sync::Arc, time::SystemTime};
use uuid::Uuid;

pub(in crate::api) const fn native_name(provider: Provider, content: bool) -> Option<&'static str> {
    use Provider::{Anthropic, Bedrock, GoogleAiStudio, Manus, Mistral, VertexAi, Xai};
    match provider {
        GoogleAiStudio if !content => Some("gemini"),
        Mistral => Some("mistral"),
        Xai => Some("xai"),
        GoogleAiStudio | Bedrock | VertexAi | Anthropic | Manus => None,
    }
}

#[derive(Clone, Copy)]
pub(in crate::api) struct Runtime {
    pub(super) clock: fn() -> DateTime<FixedOffset>,
    pub(super) now: fn() -> SystemTime,
    pub(super) unix_seconds: fn() -> i64,
    pub(super) id: fn() -> Uuid,
    pub(super) zone: fn() -> TimeZone,
}
pub(in crate::api) const SYSTEM: Runtime = Runtime {
    clock: || Utc::now().fixed_offset(),
    now: SystemTime::now,
    unix_seconds: || Utc::now().timestamp(),
    id: Uuid::new_v4,
    zone: TimeZone::system,
};

pub(in crate::api) struct NativeFiles<'call> {
    pub(in crate::api) runtime: Runtime,
    pub(in crate::api) config: &'call Config,
    pub(in crate::api) client: &'call ProxiedClient,
    pub(in crate::api) provider: Provider,
    pub(in crate::api) params: RequestParams,
    pub(in crate::api) timeout: FineTuningTimeout,
}
type Result<T> = StdResult<T, AdapterError>;
impl NativeFiles<'_> {
    pub(in crate::api) async fn content(&self, op: ContentOperation<'_>) -> Result<ContentReply> {
        let ContentOperation::Buffered { request } = op else {
            return Err(AdapterError::Reply);
        };
        let action = Action::ReadContent(request.file_id.clone());
        let response = self.execute(action).await?;
        let Reply::Bytes(body) = response.body else {
            return Err(AdapterError::Reply);
        };
        let binary = BinaryContent::from_response(UpstreamResponse {
            status: response.status,
            headers: response.headers,
            body,
        });
        Ok(ContentReply::Buffered(Box::new(binary)))
    }

    fn studio(&self) -> Option<(StudioFiles<'_>, LocalTimeContext)> {
        if self.provider != Provider::GoogleAiStudio {
            return None;
        }
        let zone = (self.runtime.zone)();
        let studio = StudioFiles {
            client: self.client,
            settings: &self.config.sections.studio_identity,
            timeout: self.timeout,
        };
        Some((studio, LocalTimeContext { zone }))
    }

    pub(in crate::api) async fn upload(&self, data: FileCreate) -> Result<FileObject> {
        let file = FileData::Tuple3 {
            filename: data.file.filename,
            content: FileBody::Bytes(data.file.data),
            content_type: data.file.content_type,
        };
        if let Some((studio, local)) = self.studio() {
            let now = (self.runtime.unix_seconds)();
            return Ok(studio.upload(&file, &self.params, now, &local).await?);
        }
        let upload = FileUploadRequest {
            file,
            purpose: Some(data.purpose.wire_name().to_owned()),
        };
        let Reply::File(record) = self.execute(Action::Upload(upload)).await?.body else {
            return Err(AdapterError::Reply);
        };
        Ok(*record)
    }

    pub(in crate::api) async fn read(&self, operation: ReadOperation<'_>) -> Result<ReadAnswer> {
        use Reply::{Batch, Batches, Bytes, Deleted, File, List};
        if let Some((studio, local)) = self.studio() {
            let item = studio.read(operation, &self.params, &local).await?;
            return Ok(ReadAnswer::File(Box::new(item)));
        }
        let action = match operation {
            ReadOperation::Retrieve { file_id } => Action::ReadFile(file_id.to_owned()),
            ReadOperation::List { purpose } => Action::List(purpose.map(str::to_owned)),
        };
        match self.execute(action).await?.body {
            File(record) => Ok(ReadAnswer::File(record)),
            List(records) => Ok(ReadAnswer::Listing(FileListing::Files(records))),
            Deleted(_) | Batch(_) | Batches(_) | Bytes(_) => Err(AdapterError::Reply),
        }
    }

    pub(super) async fn delete(&self, id: &str) -> Result<FileDeleted> {
        if let Some((studio, _local)) = self.studio() {
            return Ok(studio.delete(id, &self.params).await?);
        }
        let Reply::Deleted(result) = self.execute(Action::Delete(id.to_owned())).await?.body else {
            return Err(AdapterError::Reply);
        };
        Ok(result)
    }

    async fn execute(&self, action: Action) -> Result<Response> {
        let target = deployment(self.provider, &self.params, self.timeout)?;
        let limits = ApiLimits::default();
        let request = Request {
            call_id: (self.runtime.id)().to_string(),
            model_id: target.model_id.clone(),
            config: Some(self.config.clone()),
            client: Some(self.client.clone()),
            limits: Some(WireDecodeLimits {
                max_json_bytes: limits.max_json_bytes,
                max_items: limits.max_items,
                max_event_bytes: limits.max_event_bytes,
            }),
            normalizer: None,
            action,
        };
        let executor = Dispatch::new(vec![target], Arc::new(NoRules), Arc::new(TracingCallLog));
        let context = CallContext::start(CallInputs {
            now: self.runtime.now,
            id: self.runtime.id,
            privacy: true,
            deadline: None,
        });
        let result = dispatch::execute(&executor, request, &context).await;
        let NativeResult::Files(response) = result.map_err(DispatchError::from)? else {
            return Err(AdapterError::Reply);
        };
        if let Reply::Bytes(bytes) = &response.body
            && !(200..300).contains(&response.status)
        {
            return Err(AdapterError::Http {
                status: response.status,
                message: str::from_utf8(bytes)
                    .map_or_else(|error| error.to_string(), str::to_owned),
            });
        }
        Ok(response)
    }
}

// B036 dispatches by deployment. Only the already authorized file credentials may supply this target.
pub(super) fn deployment(
    config: Provider,
    params: &RequestParams,
    deadline: FineTuningTimeout,
) -> Result<ChatDeployment> {
    let provider =
        native_name(config, true).ok_or_else(|| AdapterError::Unsupported(config.class_name()))?;
    let timeout = match deadline {
        FineTuningTimeout::Seconds(value) => Some(value),
        FineTuningTimeout::Structured(values) => values.read,
    };
    let entry = ModelDeployment {
        model_name: provider.to_owned(),
        model_info: ModelInfo::default(),
        litellm_params: LiteLlmParams {
            model: Some(format!("{provider}/files")),
            api_base: params.api_base.clone(),
            api_key: params.api_key.clone(),
            api_version: None,
            timeout,
            stream_timeout: None,
            ssl_verify: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
    };
    Ok(ChatDeployment::resolve(&entry, &OpenAiDefaults::default())?)
}

#[derive(Debug, thiserror::Error)]
pub(in crate::api) enum AdapterError {
    #[error(transparent)]
    Deployment(#[from] DeploymentError),
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error(transparent)]
    Studio(#[from] StudioFileError),
    #[error(transparent)]
    Vertex(#[from] NativeError),
    #[error(transparent)]
    Deadline(#[from] TimeoutError),
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("Unexpected native file response")]
    Reply,
    #[error("Unsupported native file configuration: {0}")]
    Unsupported(&'static str),
}
impl From<AdapterError> for FilesError {
    fn from(error: AdapterError) -> Self {
        if let AdapterError::Vertex(NativeError::Operation(OperationError::Provider { response })) =
            &error
        {
            return Self::Status(Box::new(StatusError::from_response(
                response.status,
                &response.body,
            )));
        }
        let status = match &error {
            AdapterError::Studio(source) => source.status(),
            AdapterError::Vertex(source) => source.status(),
            AdapterError::Http { status, .. }
            | AdapterError::Dispatch(
                DispatchError::Native { status, .. } | DispatchError::Rejected { status, .. },
            ) => *status,
            AdapterError::Unsupported(_) | AdapterError::Deadline(_) => 400,
            AdapterError::Deployment(_) | AdapterError::Dispatch(_) | AdapterError::Reply => 500,
        };
        Self::Status(Box::new(StatusError {
            status,
            message: error.to_string(),
            error_type: None,
            param: None,
            code: None,
        }))
    }
}

pub(in crate::api) async fn vertex_file(
    deployment: &VertexServicePrepared,
    operation: FileOperation<'_>,
    timeout: &FineTuningTimeout,
    transport: &ProxiedClient,
    credentials: &CredentialCache,
) -> Result<Box<FileObject>> {
    let zone = (SYSTEM.zone)();
    let services = Services {
        transport,
        credentials,
        fetcher: &(),
        local: &LocalTimeContext { zone },
    };
    let deadline = sdk_timeout(timeout).duration()?;
    let result = run_file(deployment, operation, deadline, &services).await?;
    let VertexServiceResult::File(file) = result else {
        return Err(AdapterError::Reply);
    };
    Ok(file)
}
