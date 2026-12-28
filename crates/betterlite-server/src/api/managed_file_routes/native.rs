use std::fmt::Display;
use std::sync::Arc;
use std::time::SystemTime;

use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer, ReadOperation};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::xai_mistral::dispatch::{self, Action, Request, Result as NativeResult};
use betterlite_core::xai_mistral::native::{Reply, Response};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::{BinaryContent, FileCreate, FileDeleted, FileObject};
use betterlite_openai::mistral_files::transformation::FileUploadRequest;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_provider::api::file_provider_selection::FileProviderConfig;
use betterlite_provider::studio_dispatch::files::{StudioFileError, StudioFiles};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::studio_files::RequestParams;
use chrono::Utc;
use jiff::tz::TimeZone;
use uuid::Uuid;

pub(in crate::api) struct NativeFiles<'call> {
    pub(in crate::api) config: &'call Config,
    pub(in crate::api) client: &'call ProxiedClient,
    pub(in crate::api) provider: FileProviderConfig,
    pub(in crate::api) params: RequestParams,
    pub(in crate::api) timeout: FineTuningTimeout,
}

impl NativeFiles<'_> {
    pub(in crate::api) async fn upload(&self, data: FileCreate) -> Result<FileObject, FilesError> {
        if self.provider == FileProviderConfig::GoogleAiStudio {
            let local = LocalTimeContext {
                zone: TimeZone::system(),
            };
            let studio = StudioFiles {
                client: self.client,
                settings: &self.config.sections.studio_identity,
                timeout: self.timeout,
            };
            return studio
                .upload(data.file, &self.params, Utc::now().timestamp(), &local)
                .await
                .map_err(studio_error);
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
            return Err(failure(500, &"Expected a file response"));
        };
        Ok(*record)
    }

    pub(in crate::api) async fn read(
        &self,
        operation: ReadOperation<'_>,
    ) -> Result<ReadAnswer, FilesError> {
        if self.provider == FileProviderConfig::GoogleAiStudio {
            let local = LocalTimeContext {
                zone: TimeZone::system(),
            };
            let studio = StudioFiles {
                client: self.client,
                settings: &self.config.sections.studio_identity,
                timeout: self.timeout,
            };
            let item = studio
                .read(operation, &self.params, &local)
                .await
                .map_err(studio_error)?;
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
                Err(failure(500, &"Expected a file or file list"))
            }
        }
    }

    pub(in crate::api) async fn content(&self, id: &str) -> Result<BinaryContent, FilesError> {
        let response = self.execute(Action::ReadContent(id.to_owned())).await?;
        let Reply::Bytes(body) = response.body else {
            return Err(failure(500, &"Expected file content"));
        };
        Ok(BinaryContent::from_response(UpstreamResponse {
            status: response.status,
            headers: response.headers,
            body,
        }))
    }

    pub(super) async fn delete(&self, id: &str) -> Result<FileDeleted, FilesError> {
        let response = self.execute(Action::Delete(id.to_owned())).await?;
        let Reply::Deleted(result) = response.body else {
            return Err(failure(500, &"Expected a file deletion result"));
        };
        Ok(result)
    }

    async fn execute(&self, action: Action) -> Result<Response, FilesError> {
        let target = deployment(self.provider, &self.params, self.timeout)?;
        let limits = ApiLimits::default();
        let request = Request {
            call_id: Uuid::new_v4().to_string(),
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
            now: SystemTime::now,
            id: Uuid::new_v4,
            privacy: true,
            deadline: None,
        });
        let NativeResult::Files(response) = dispatch::execute(&executor, request, &context)
            .await
            .map_err(|error| failure(500, &error))?
        else {
            return Err(failure(500, &"Expected a file response"));
        };
        if let Reply::Bytes(bytes) = &response.body {
            StatusError::check(response.status, bytes)?;
        }
        Ok(response)
    }
}

// B036 dispatches by deployment. Only the already authorized file credentials may supply this target.
pub(super) fn deployment(
    config: FileProviderConfig,
    params: &RequestParams,
    deadline: FineTuningTimeout,
) -> Result<ChatDeployment, FilesError> {
    let provider = match config {
        FileProviderConfig::Xai => "xai",
        FileProviderConfig::Mistral => "mistral",
        other => return Err(failure(400, &other.class_name())),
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
    ChatDeployment::resolve(&entry, &OpenAiDefaults::default())
        .map_err(|error| failure(500, &error))
}

fn studio_error(error: StudioFileError) -> FilesError {
    match error {
        StudioFileError::Provider(source) => source,
        other => failure(other.status(), &other),
    }
}

fn failure(status: u16, error: &dyn Display) -> FilesError {
    FilesError::Status(Box::new(StatusError {
        status,
        message: error.to_string(),
        error_type: None,
        param: None,
        code: None,
    }))
}
