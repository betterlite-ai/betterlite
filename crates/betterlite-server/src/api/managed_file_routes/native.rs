use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_content_stream::target::{
    ContentOperation, ContentReply, GenericContent,
};
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer, ReadOperation};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::xai_mistral::dispatch::{self, Action, Request, Result as NativeResult};
use betterlite_core::xai_mistral::native::{Reply, Response};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError, OpenAiDefaults};
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::{BinaryContent, FileCreate, FileDeleted, FileObject};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_provider::api::file_provider_selection::FileProviderConfig as Provider;
use betterlite_provider::studio_dispatch::files::{StudioFileError, StudioFiles};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_files::RequestParams;
use chrono::{DateTime, FixedOffset, Utc};
use jiff::tz::TimeZone;
use uuid::Uuid;

pub(in crate::api) const fn supported(provider: Provider, content: bool) -> bool {
    match provider {
        Provider::GoogleAiStudio => !content,
        Provider::Mistral | Provider::Xai => true,
        Provider::Bedrock | Provider::VertexAi | Provider::Anthropic | Provider::Manus => false,
    }
}

#[derive(Clone, Copy)]
pub(in crate::api) struct Runtime {
    pub(super) clock: fn() -> DateTime<FixedOffset>,
    pub(super) now: fn() -> SystemTime,
    pub(super) id: fn() -> Uuid,
    pub(super) zone: fn() -> TimeZone,
}

pub(in crate::api) const SYSTEM: Runtime = Runtime {
    clock: || Utc::now().fixed_offset(),
    now: SystemTime::now,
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

pub(in crate::api) async fn content(
    config: &Config,
    client: &ProxiedClient,
    runtime: Runtime,
    content: GenericContent<'_, Provider, ()>,
    operation: ContentOperation<'_>,
) -> Result<ContentReply, AdapterError> {
    let ContentOperation::Buffered { request } = operation else {
        return Err(AdapterError::Reply);
    };
    let files = NativeFiles {
        config,
        client,
        runtime,
        provider: content.config,
        params: RequestParams {
            api_key: content.params.api_key,
            api_base: content.params.api_base,
        },
        timeout: content.mode.timeout,
    };
    let response = files
        .execute(Action::ReadContent(request.file_id.clone()))
        .await?;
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

impl NativeFiles<'_> {
    fn studio(&self) -> Option<(StudioFiles<'_>, LocalTimeContext)> {
        if self.provider != Provider::GoogleAiStudio {
            return None;
        }
        let local = LocalTimeContext {
            zone: (self.runtime.zone)(),
        };
        let studio = StudioFiles {
            client: self.client,
            settings: &self.config.sections.studio_identity,
            timeout: self.timeout,
        };
        Some((studio, local))
    }

    pub(in crate::api) async fn upload(
        &self,
        data: FileCreate,
    ) -> Result<FileObject, AdapterError> {
        if let Some((studio, local)) = self.studio() {
            let now = DateTime::<Utc>::from((self.runtime.now)()).timestamp();
            return Ok(studio.upload(data.file, &self.params, now, &local).await?);
        }
        let upload = FileUploadRequest {
            file: FileData::Tuple3 {
                filename: data.file.filename,
                content: FileBody::Bytes(data.file.data),
                content_type: data.file.content_type,
            },
            purpose: Some(data.purpose.wire_name().to_owned()),
        };
        let response = self.execute(Action::Upload(upload)).await?;
        let Reply::File(record) = response.body else {
            return Err(AdapterError::Reply);
        };
        Ok(*record)
    }

    pub(in crate::api) async fn read(
        &self,
        operation: ReadOperation<'_>,
    ) -> Result<ReadAnswer, AdapterError> {
        if let Some((studio, local)) = self.studio() {
            let item = studio.read(operation, &self.params, &local).await?;
            return Ok(ReadAnswer::File(Box::new(item)));
        }
        let action = match operation {
            ReadOperation::Retrieve { file_id } => Action::ReadFile(file_id.to_owned()),
            ReadOperation::List { purpose } => Action::List(purpose.map(str::to_owned)),
        };
        match self.execute(action).await?.body {
            Reply::File(record) => Ok(ReadAnswer::File(record)),
            Reply::List(records) => Ok(ReadAnswer::Listing(FileListing::Files(records))),
            Reply::Deleted(_) | Reply::Batch(_) | Reply::Batches(_) | Reply::Bytes(_) => {
                Err(AdapterError::Reply)
            }
        }
    }

    pub(super) async fn delete(&self, id: &str) -> Result<FileDeleted, AdapterError> {
        if let Some((studio, _local)) = self.studio() {
            return Ok(studio.delete(id, &self.params).await?);
        }
        let response = self.execute(Action::Delete(id.to_owned())).await?;
        let Reply::Deleted(result) = response.body else {
            return Err(AdapterError::Reply);
        };
        Ok(result)
    }

    async fn execute(&self, action: Action) -> Result<Response, AdapterError> {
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
        let NativeResult::Files(response) = dispatch::execute(&executor, request, &context)
            .await
            .map_err(DispatchError::from)?
        else {
            return Err(AdapterError::Reply);
        };
        if let Reply::Bytes(bytes) = &response.body
            && !(200..300).contains(&response.status)
        {
            return Err(AdapterError::Http {
                status: response.status,
                message: String::from_utf8_lossy(bytes).into_owned(),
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
) -> Result<ChatDeployment, AdapterError> {
    let provider = match config {
        Provider::Xai => "xai",
        Provider::Mistral => "mistral",
        Provider::GoogleAiStudio
        | Provider::VertexAi
        | Provider::Bedrock
        | Provider::Manus
        | Provider::Anthropic => {
            return Err(AdapterError::Unsupported(config.class_name()));
        }
    };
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
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error("Unexpected native file response")]
    Reply,
    #[error("Unsupported native file configuration: {0}")]
    Unsupported(&'static str),
}

impl From<AdapterError> for FilesError {
    fn from(error: AdapterError) -> Self {
        let status = match &error {
            AdapterError::Studio(source) => source.status(),
            AdapterError::Http { status, .. }
            | AdapterError::Dispatch(
                DispatchError::Native { status, .. } | DispatchError::Rejected { status, .. },
            ) => *status,
            AdapterError::Unsupported(_) => 400,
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
